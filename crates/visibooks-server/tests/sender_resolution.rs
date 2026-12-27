//! Integration tests for issues #101 (sender address to vendor resolution) and
//! #102 (`document.classify` deterministic_v2 classifier).
//!
//! Ports Rails:
//! - `spec/services/books/sender_contact_resolver_spec.rb`
//! - `spec/services/books/sender_addresses_spec.rb`
//! - `spec/services/books/document_classifier_spec.rb`
//!
//! Also covers `vendor.get` SEAM(#101) wiring, `contact.merge` de-duplication,
//! per-company forwarders (manual + automatic multi-vendor marking), RLS
//! isolation, and permission checks.

mod common;

use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::access;

fn id_of(v: &Value, key: &str) -> Uuid {
    Uuid::parse_str(v[key]["id"].as_str().unwrap()).unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, payload: Value) -> Uuid {
    id_of(
        &TestApp::ok(app.run(actor, company, "contact.create", payload).await),
        "contact",
    )
}

#[tokio::test]
async fn sender_resolution_learned_email_shared_archived_customer_and_rls_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;

    let riverfront = create_contact(
        &app,
        &owner,
        company_a,
        json!({
            "name": "Riverfront Bins",
            "contact_type": "vendor",
            "email": "orders@northwind.example",
        }),
    )
    .await;

    // Learn a sender address with display name & mixed case.
    let learned = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.learn_sender_address",
            json!({
                "contact_id": riverfront,
                "address": "Sam Rivera <Billing@RiverfrontBins.Example>",
            }),
        )
        .await,
    );
    assert_eq!(learned["sender_address"]["address"], "billing@riverfrontbins.example");
    assert_eq!(learned["marked_as_forwarder"], false);

    // Event logged.
    let events = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await);
    assert!(events["events"].as_array().unwrap().iter().any(|e| {
        e["kind"] == "contact.sender_address_learned"
            && e["payload"]["address"] == "billing@riverfrontbins.example"
            && e["payload"]["contact_id"] == riverfront.to_string()
    }));

    // Resolves learned sender address (with display name & mixed case).
    let res = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "Sam Rivera <BILLING@riverfrontbins.example>" }),
        )
        .await,
    );
    assert_eq!(res["outcome"], "resolved");
    assert_eq!(res["normalized_address"], "billing@riverfrontbins.example");
    assert_eq!(res["contact_id"], riverfront.to_string());
    assert_eq!(res["contact_name"], "Riverfront Bins");
    assert_eq!(res["ap_owner"], "visibooks");

    // Resolves contact's own email.
    let res_own = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "orders@northwind.example" }),
        )
        .await,
    );
    assert_eq!(res_own["outcome"], "resolved");
    assert_eq!(res_own["contact_id"], riverfront.to_string());

    // Unknown address.
    let res_unknown = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "nobody@unknown.example" }),
        )
        .await,
    );
    assert_eq!(res_unknown["outcome"], "unknown");
    assert!(res_unknown["contact_id"].is_null());

    // Another company does not see company_a's vendor or learned address (RLS).
    let res_other_company = TestApp::ok(
        app.run(
            &owner,
            company_b,
            "contact.resolve_sender",
            json!({ "from": "billing@riverfrontbins.example" }),
        )
        .await,
    );
    assert_eq!(res_other_company["outcome"], "unknown");

    // Shared email across two active vendors -> `shared`, resolves to nothing.
    let other_hauler = create_contact(
        &app,
        &owner,
        company_a,
        json!({
            "name": "Other Hauler",
            "contact_type": "vendor",
            "email": "orders@northwind.example",
        }),
    )
    .await;
    let res_shared = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "orders@northwind.example" }),
        )
        .await,
    );
    assert_eq!(res_shared["outcome"], "shared");
    assert!(res_shared["contact_id"].is_null());

    // Archiving one of the two shared vendors restores unique resolution to the active one.
    TestApp::ok(
        app.run(&owner, company_a, "contact.archive", json!({ "id": other_hauler }))
            .await,
    );
    let res_after_archive = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "orders@northwind.example" }),
        )
        .await,
    );
    assert_eq!(res_after_archive["outcome"], "resolved");
    assert_eq!(res_after_archive["contact_id"], riverfront.to_string());

    // Customer-only contact is ignored by resolver and rejected by learn.
    let customer = create_contact(
        &app,
        &owner,
        company_a,
        json!({
            "name": "Cedar Retail",
            "contact_type": "customer",
            "email": "cust@cedar.example",
        }),
    )
    .await;
    let res_cust = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "cust@cedar.example" }),
        )
        .await,
    );
    assert_eq!(res_cust["outcome"], "unknown");
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "contact.learn_sender_address",
                json!({ "contact_id": customer, "address": "ap@cedar.example" }),
            )
            .await
        ),
        "not_a_vendor"
    );

    // Dual-sided (`both`) contact resolves cleanly.
    let dual = create_contact(
        &app,
        &owner,
        company_a,
        json!({
            "name": "Dual Partner",
            "contact_type": "both",
            "email": "dual@partner.example",
        }),
    )
    .await;
    let res_dual = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "dual@partner.example" }),
        )
        .await,
    );
    assert_eq!(res_dual["outcome"], "resolved");
    assert_eq!(res_dual["contact_id"], dual.to_string());

    // Archiving Riverfront Bins causes its learned address to stop resolving.
    TestApp::ok(
        app.run(&owner, company_a, "contact.archive", json!({ "id": riverfront }))
            .await,
    );
    let res_archived = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.resolve_sender",
            json!({ "from": "billing@riverfrontbins.example" }),
        )
        .await,
    );
    assert_eq!(res_archived["outcome"], "unknown");

    // Learning on an archived contact is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "contact.learn_sender_address",
                json!({ "contact_id": riverfront, "address": "new@riverfrontbins.example" }),
            )
            .await
        ),
        "contact_archived"
    );
}

#[tokio::test]
async fn learn_sender_address_guards_own_users_duplicates_list_remove_and_auto_forwarder() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;

    // Create a member with a predictable email so we can test `own_user_address`.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let member_person = access::upsert_person(
        &mut tx,
        "https://issuer.test",
        &format!("member-{}", Uuid::new_v4()),
        "alex.staff@northwind.example",
        "Alex Staff",
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let member_actor = Actor::Person {
        person_id: member_person.id,
    };
    app.grant(company, &member_actor, Role::Accountant).await;

    let vendor_a = create_contact(
        &app,
        &owner,
        company,
        json!({
            "name": "Metro Dumpster",
            "contact_type": "vendor",
            "email": "own@metrodumpster.example",
        }),
    )
    .await;
    let vendor_b = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Harbor Hauling", "contact_type": "vendor" }),
    )
    .await;
    let vendor_c = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Summit Freight", "contact_type": "vendor" }),
    )
    .await;

    // Declines own user's email (case-insensitive + display name).
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "contact.learn_sender_address",
                json!({
                    "contact_id": vendor_a,
                    "address": "Alex <ALEX.STAFF@northwind.example>",
                }),
            )
            .await
        ),
        "own_user_address"
    );

    // Declines blank / invalid address.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "contact.learn_sender_address",
                json!({ "contact_id": vendor_a, "address": "not an address" }),
            )
            .await
        ),
        "invalid_input"
    );

    // Already the contact's own email -> no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "contact.learn_sender_address",
                json!({ "contact_id": vendor_a, "address": "OWN@metrodumpster.example" }),
            )
            .await
        ),
        "no_change"
    );

    // Learn first address on vendor_a, then duplicate -> no_change.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": vendor_a, "address": "ap@metrodumpster.example" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "contact.learn_sender_address",
                json!({ "contact_id": vendor_a, "address": "AP@MetroDumpster.Example" }),
            )
            .await
        ),
        "no_change"
    );

    // List (filtered and unfiltered) and remove.
    let listed = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.list_sender_addresses",
            json!({ "contact_id": vendor_a }),
        )
        .await,
    );
    assert_eq!(listed["sender_addresses"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sender_addresses"][0]["address"], "ap@metrodumpster.example");

    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.remove_sender_address",
            json!({ "contact_id": vendor_a, "address": "ap@metrodumpster.example" }),
        )
        .await,
    );
    let listed_after = TestApp::ok(app.run(&owner, company, "contact.list_sender_addresses", empty()).await);
    assert!(listed_after["sender_addresses"].as_array().unwrap().is_empty());

    // Automatic forwarder marking: learn the same address on vendor_a, then vendor_b.
    let first = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": vendor_a, "address": "dispatch@broker.example" }),
        )
        .await,
    );
    assert_eq!(first["marked_as_forwarder"], false);
    assert_eq!(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.resolve_sender",
                json!({ "from": "dispatch@broker.example" }),
            )
            .await
        )["outcome"],
        "resolved"
    );

    let second = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": vendor_b, "address": "Dispatch <dispatch@broker.example>" }),
        )
        .await,
    );
    assert_eq!(second["marked_as_forwarder"], true);

    // Now it is in sender_forwarder.list as auto_multi_vendor and resolves to `forwarder`.
    let fwds = TestApp::ok(app.run(&owner, company, "sender_forwarder.list", empty()).await);
    let fwd_list = fwds["forwarders"].as_array().unwrap();
    assert_eq!(fwd_list.len(), 1);
    assert_eq!(fwd_list[0]["address"], "dispatch@broker.example");
    assert_eq!(fwd_list[0]["source"], "auto_multi_vendor");

    let resolved_fwd = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.resolve_sender",
            json!({ "from": "dispatch@broker.example" }),
        )
        .await,
    );
    assert_eq!(resolved_fwd["outcome"], "forwarder");
    assert!(resolved_fwd["contact_id"].is_null());

    // Even after archiving vendor_b, the address stays a forwarder and never resolves.
    TestApp::ok(
        app.run(&owner, company, "contact.archive", json!({ "id": vendor_b }))
            .await,
    );
    let still_fwd = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.resolve_sender",
            json!({ "from": "dispatch@broker.example" }),
        )
        .await,
    );
    assert_eq!(still_fwd["outcome"], "forwarder");

    // Learning the forwarder address on a third vendor is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "contact.learn_sender_address",
                json!({ "contact_id": vendor_c, "address": "dispatch@broker.example" }),
            )
            .await
        ),
        "sender_is_forwarder"
    );

    // Admin can manually add, annotate, and remove forwarders; non-admin & agents cannot.
    let viewer = app.person("Val Viewer").await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    assert_eq!(
        code(
            app.run(
                &member_actor,
                company,
                "sender_forwarder.add",
                json!({ "address": "mailroom@northwind.example" }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&member_actor, company, "sender_forwarder.list", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "sender_forwarder.add",
                json!({ "address": "mailroom@northwind.example" }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                company,
                "contact.learn_sender_address",
                json!({ "contact_id": vendor_c, "address": "ap@summit.example" }),
            )
            .await
        ),
        "forbidden"
    );

    // Agent with Prepare scope CAN learn a sender address (acting on a person's answer).
    let agent_learned = TestApp::ok(
        app.run(
            &agent,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": vendor_c, "address": "ap@summit.example" }),
        )
        .await,
    );
    assert_eq!(agent_learned["sender_address"]["address"], "ap@summit.example");

    // Admin adds a manual forwarder that overrides even an existing vendor's email.
    let added = TestApp::ok(
        app.run(
            &owner,
            company,
            "sender_forwarder.add",
            json!({
                "address": "Mailroom <own@metrodumpster.example>",
                "note": "Shared front-desk scanner",
            }),
        )
        .await,
    );
    assert_eq!(added["forwarder"]["address"], "own@metrodumpster.example");
    assert_eq!(added["forwarder"]["source"], "manual");
    assert_eq!(added["forwarder"]["note"], "Shared front-desk scanner");

    assert_eq!(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.resolve_sender",
                json!({ "from": "own@metrodumpster.example" }),
            )
            .await
        )["outcome"],
        "forwarder"
    );

    // Removing the manual forwarder lets the vendor's email resolve again.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "sender_forwarder.remove",
            json!({ "address": "own@metrodumpster.example" }),
        )
        .await,
    );
    let restored = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.resolve_sender",
            json!({ "from": "own@metrodumpster.example" }),
        )
        .await,
    );
    assert_eq!(restored["outcome"], "resolved");
    assert_eq!(restored["contact_id"], vendor_a.to_string());
}

#[tokio::test]
async fn contact_merge_carries_and_deduplicates_learned_sender_addresses_and_delete_guards_them() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;

    let survivor = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Northwind Hauling", "contact_type": "vendor" }),
    )
    .await;
    let merged = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Northwind Hauling LLC", "contact_type": "vendor" }),
    )
    .await;

    // Learn unique addresses on each plus one overlapping address (which auto-marks as forwarder;
    // we remove the forwarder afterwards to verify clean resolution to survivor post-merge).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": survivor, "address": "billing@northwind.example" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": survivor, "address": "shared@northwind.example" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": merged, "address": "shared@northwind.example" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({ "contact_id": merged, "address": "ar@northwind-legacy.example" }),
        )
        .await,
    );

    // contact.delete refuses while learned sender addresses reference the contact.
    assert_eq!(
        code(
            app.confirm(&owner, company, "contact.delete", json!({ "id": merged }))
                .await
        ),
        "contact_in_use"
    );

    // Merge merged -> survivor: moves ar@northwind-legacy.example and drops duplicate shared@northwind.example.
    let res = TestApp::ok(
        app.confirm(
            &owner,
            company,
            "contact.merge",
            json!({
                "survivor_contact_id": survivor,
                "merged_contact_id": merged,
            }),
        )
        .await,
    );
    assert_eq!(res["moves"]["contact_sender_addresses"], 1);
    assert_eq!(res["dropped_as_duplicate"]["contact_sender_addresses"], 1);

    // Survivor now owns all 3 distinct addresses.
    let listed = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.list_sender_addresses",
            json!({ "contact_id": survivor }),
        )
        .await,
    );
    let addrs: Vec<&str> = listed["sender_addresses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["address"].as_str().unwrap())
        .collect();
    assert_eq!(
        addrs,
        vec![
            "ar@northwind-legacy.example",
            "billing@northwind.example",
            "shared@northwind.example"
        ]
    );

    // Carried address resolves to survivor immediately.
    let resolved = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.resolve_sender",
            json!({ "from": "ar@northwind-legacy.example" }),
        )
        .await,
    );
    assert_eq!(resolved["outcome"], "resolved");
    assert_eq!(resolved["contact_id"], survivor.to_string());
}

#[tokio::test]
async fn vendor_get_uses_learned_sender_addresses_and_respects_forwarders() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;

    let riverfront = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Riverfront Bins", "contact_type": "vendor" }),
    )
    .await;
    let dumpster = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Dumpster", "contact_type": "vendor" }),
    )
    .await;
    let quickhaul = create_contact(
        &app,
        &owner,
        company,
        json!({ "name": "Quickhaul Dumpster", "contact_type": "vendor" }),
    )
    .await;

    TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.learn_sender_address",
            json!({
                "contact_id": riverfront,
                "address": "Sam <billing@riverfrontbins.example>",
            }),
        )
        .await,
    );

    // 1. Blank/trade name resolves via learned sender address (even when "Dumpster"
    // would otherwise match via normalized containment).
    let by_sender_outranking_containment = TestApp::ok(
        app.run(
            &owner,
            company,
            "vendor.get",
            json!({
                "name": "Metro Dumpster Co",
                "email_from": "Sam Rivera <Billing@RiverfrontBins.Example>",
            }),
        )
        .await,
    );
    assert_eq!(by_sender_outranking_containment["vendor"]["id"], riverfront.to_string());

    // 2. Sender alone (no name) resolves via learned sender address.
    let by_sender_only = TestApp::ok(
        app.run(
            &owner,
            company,
            "vendor.get",
            json!({ "email_from": "billing@riverfrontbins.example" }),
        )
        .await,
    );
    assert_eq!(by_sender_only["vendor"]["id"], riverfront.to_string());

    // 3. Literal page name still outranks sender address.
    let by_literal_name = TestApp::ok(
        app.run(
            &owner,
            company,
            "vendor.get",
            json!({
                "name": "Quickhaul Dumpster",
                "email_from": "billing@riverfrontbins.example",
            }),
        )
        .await,
    );
    assert_eq!(by_literal_name["vendor"]["id"], quickhaul.to_string());

    // 4. Once marked as a forwarder, `vendor.get` no longer resolves by that sender
    // (falling through to containment -> `Dumpster`, or `vendor_not_found` when sender-only).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "sender_forwarder.add",
            json!({ "address": "billing@riverfrontbins.example" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "vendor.get",
                json!({ "email_from": "billing@riverfrontbins.example" }),
            )
            .await
        ),
        "vendor_not_found"
    );
    let fallback_containment = TestApp::ok(
        app.run(
            &owner,
            company,
            "vendor.get",
            json!({
                "name": "Metro Dumpster Co",
                "email_from": "billing@riverfrontbins.example",
            }),
        )
        .await,
    );
    assert_eq!(fallback_containment["vendor"]["id"], dumpster.to_string());
}

#[tokio::test]
async fn document_classify_command_ports_rails_specs_and_misrouted_receipt_fixture() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let viewer = app.person("Val Viewer").await;
    let company = app.company(&owner).await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent, _) = app.agent(company, &owner, &[Permission::Read]).await;

    // Port of Rails spec: forwarder orders@ mailbox does not tip PDF invoice to receipt.
    let bill = TestApp::ok(
        app.run(
            &viewer,
            company,
            "document.classify",
            json!({
                "filename": "104200-101.pdf",
                "content_type": "application/pdf",
                "subject": "Fwd: Northwind invoice",
                "sender": "Orders <orders@northwind.example>",
            }),
        )
        .await,
    );
    assert_eq!(bill["document_type"], "bill");
    assert_eq!(bill["bill_score"], 3);
    assert_eq!(bill["receipt_score"], 0);
    assert_eq!(bill["method"], "deterministic_v2");
    let bill_signals = bill["signals"].as_array().unwrap();
    assert!(bill_signals.iter().any(|s| s == "pdf_attachment"));
    assert!(bill_signals.iter().any(|s| s == "keyword:invoice"));
    assert!(!bill_signals.iter().any(|s| s == "keyword:order"));

    // Port of Rails spec: standalone "order" still counts as receipt.
    let order_receipt = TestApp::ok(
        app.run(
            &agent,
            company,
            "document.classify",
            json!({
                "filename": "confirmation.png",
                "content_type": "image/png",
                "subject": "Your order has shipped",
            }),
        )
        .await,
    );
    assert_eq!(order_receipt["document_type"], "receipt");
    assert_eq!(order_receipt["receipt_score"], 4);
    assert!(
        order_receipt["signals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "keyword:order")
    );

    // Misrouted-receipt fixture: card receipt PDF emailed from mailbox whose name
    // contains "invoices", with "Thank you" and "card ending 1234" on first page.
    let misrouted = TestApp::ok(
        app.run(
            &agent,
            company,
            "document.classify",
            json!({
                "filename": "scan-004.pdf",
                "content_type": "application/pdf",
                "subject": "Fwd: office supplies",
                "sender": "Invoices <invoices@northwind.example>",
                "body_text": "See attached.",
                "first_page_text": "Thank you for shopping with Northwind Supply.\nCharged to card ending 1234.",
            }),
        )
        .await,
    );
    assert_eq!(misrouted["document_type"], "receipt");
    assert_eq!(misrouted["bill_score"], 1);
    assert_eq!(misrouted["receipt_score"], 6);
    let misrouted_signals = misrouted["signals"].as_array().unwrap();
    assert!(misrouted_signals.iter().any(|s| s == "content:thank_you"));
    assert!(misrouted_signals.iter().any(|s| s == "content:card_last4"));
    assert!(!misrouted_signals.iter().any(|s| s == "keyword:invoice"));

    // Read command emits no events.
    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    assert!(events["events"].as_array().unwrap().is_empty());

    // Unknown fields are rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "document.classify",
                json!({ "filename": "x.pdf", "bogus": true }),
            )
            .await
        ),
        "invalid_input"
    );
}

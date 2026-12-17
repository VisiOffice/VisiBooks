mod common;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::merchant_mapping::LearnAction;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::merchant_mappings::{self, ActorRef, WriteError};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        other => panic!("expected Person actor, got {other:?}"),
    }
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, number: &str, name: &str, kind: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({ "number": number, "name": name, "account_type": kind }),
        )
        .await,
    );
    id_of(&res, "account")
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "vendor" }),
        )
        .await,
    );
    id_of(&res, "contact")
}

async fn setup_csv_feed(app: &TestApp, owner: &Actor, company: Uuid, gl_account: Uuid) -> (Uuid, Uuid) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "CSV Import",
                "account_ids": [gl_account]
            }),
        )
        .await,
    );
    let conn_id = id_of(&created, "connection");
    let feed_id = Uuid::parse_str(
        created["connection"]["feed_accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fa| fa["account_id"] == gl_account.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    (conn_id, feed_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_id: Uuid,
    external_id: &str,
    posted_on: &str,
    amount_cents: i64,
    description: Option<&str>,
) -> Uuid {
    let at = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description,
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({ "id": external_id }),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        at,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
}

// Ported from spec/requests/api/books/merchant_mappings_spec.rb.
#[tokio::test]
async fn crud_isolation_validation_and_permissions() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let viewer = app.person("Viewer").await;
    let other_owner = app.person("Bob").await;

    let c = app.company(&owner).await;
    let other_c = app.company(&other_owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let aws_contact = create_contact(&app, &owner, c, "AWS").await;
    let new_contact = create_contact(&app, &owner, c, "New Vendor").await;
    let hosting_acct = create_account(&app, &owner, c, "5100", "Cloud Hosting", "expense").await;
    let other_contact = create_contact(&app, &other_owner, other_c, "Other Vendor").await;
    let other_acct = create_account(&app, &other_owner, other_c, "5100", "Other Expense", "expense").await;

    // Create mapping (name preserved as supplied, trimmed).
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "merchant_mapping.create",
            json!({
                "normalized_merchant_name": "  ACME CORP  ",
                "contact_id": aws_contact,
                "default_account_id": hosting_acct,
            }),
        )
        .await,
    );
    let m = &created["merchant_mapping"];
    let m_id = id_of(&created, "merchant_mapping");
    assert_eq!(m["normalized_merchant_name"], "ACME CORP");
    assert_eq!(m["contact_id"], aws_contact.to_string());
    assert_eq!(m["contact_name"], "AWS");
    assert_eq!(m["default_account_id"], hosting_acct.to_string());
    assert_eq!(m["default_account_name"], "Cloud Hosting");
    assert_eq!(m["use_count"], 1);
    assert_eq!(m["override_count"], 0);
    assert_eq!(m["confidence_score"], 1.0);
    assert_eq!(m["override_rate"], 0.0);
    assert_eq!(m["auto_apply_eligible"], true);
    assert_eq!(m["high_override_rate"], false);
    assert_eq!(m["created_by_name"], "Alice");

    // Blank name rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "   ", "contact_id": aws_contact })
            )
            .await
        ),
        "invalid_input"
    );

    // Duplicate name in same company refused; same name in another company allowed.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "ACME CORP" })
            )
            .await
        ),
        "duplicate_merchant_mapping"
    );
    TestApp::ok(
        app.run(
            &other_owner,
            other_c,
            "merchant_mapping.create",
            json!({
                "normalized_merchant_name": "ACME CORP",
                "contact_id": other_contact,
            }),
        )
        .await,
    );

    // Cross-company contact/account FKs refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "CROSS CONTACT", "contact_id": other_contact })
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
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "CROSS ACCT", "default_account_id": other_acct })
            )
            .await
        ),
        "account_not_found"
    );

    // List only returns current company's mappings.
    let listed = TestApp::ok(app.run(&owner, c, "merchant_mapping.list", empty()).await);
    assert_eq!(listed["merchant_mappings"].as_array().unwrap().len(), 1);
    assert_eq!(listed["merchant_mappings"][0]["id"], m_id.to_string());

    // Get by id works for current company and returns not_found for other company.
    let fetched = TestApp::ok(app.run(&owner, c, "merchant_mapping.get", json!({ "id": m_id })).await);
    assert_eq!(fetched["merchant_mapping"]["normalized_merchant_name"], "ACME CORP");
    assert_eq!(
        code(
            app.run(&other_owner, other_c, "merchant_mapping.get", json!({ "id": m_id }))
                .await
        ),
        "not_found"
    );

    // Update contact and clear default_account_id via explicit null.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "merchant_mapping.update",
            json!({
                "id": m_id,
                "contact_id": new_contact,
                "default_account_id": null,
            }),
        )
        .await,
    );
    assert_eq!(updated["merchant_mapping"]["contact_id"], new_contact.to_string());
    assert_eq!(updated["merchant_mapping"]["contact_name"], "New Vendor");
    assert!(updated["merchant_mapping"]["default_account_id"].is_null());
    assert_eq!(updated["merchant_mapping"]["auto_apply_eligible"], false);

    // No-op update returns no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "merchant_mapping.update",
                json!({ "id": m_id, "contact_id": new_contact })
            )
            .await
        ),
        "no_change"
    );

    // Preview does not mutate.
    let prev = TestApp::ok(
        app.preview(
            &owner,
            c,
            "merchant_mapping.update",
            json!({ "id": m_id, "normalized_merchant_name": "PREVIEW ONLY" }),
        )
        .await,
    );
    assert_eq!(prev["preview"], true);
    assert_eq!(prev["merchant_mapping"]["normalized_merchant_name"], "PREVIEW ONLY");
    let still = TestApp::ok(app.run(&owner, c, "merchant_mapping.get", json!({ "id": m_id })).await);
    assert_eq!(still["merchant_mapping"]["normalized_merchant_name"], "ACME CORP");

    // Viewer can read, cannot write.
    TestApp::ok(app.run(&viewer, c, "merchant_mapping.list", empty()).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "VIEWER TEST" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "merchant_mapping.delete", json!({ "id": m_id }))
                .await
        ),
        "forbidden"
    );

    // Prepare agent can create/update/delete; read-only agent cannot.
    let (ro_agent, _) = app.agent(c, &owner, &[Permission::Read]).await;
    TestApp::ok(app.run(&ro_agent, c, "merchant_mapping.list", empty()).await);
    assert_eq!(
        code(
            app.run(
                &ro_agent,
                c,
                "merchant_mapping.create",
                json!({ "normalized_merchant_name": "RO AGENT" })
            )
            .await
        ),
        "mutation_not_authorized"
    );

    let (prep_agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let agent_created = TestApp::ok(
        app.run(
            &prep_agent,
            c,
            "merchant_mapping.create",
            json!({ "normalized_merchant_name": "AGENT LEARNED" }),
        )
        .await,
    );
    let agent_m_id = id_of(&agent_created, "merchant_mapping");
    assert_eq!(agent_created["merchant_mapping"]["created_by_kind"], "agent");
    TestApp::ok(
        app.run(&prep_agent, c, "merchant_mapping.delete", json!({ "id": agent_m_id }))
            .await,
    );

    // Delete original mapping.
    let del = TestApp::ok(
        app.run(&owner, c, "merchant_mapping.delete", json!({ "id": m_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(app.run(&owner, c, "merchant_mapping.get", json!({ "id": m_id })).await),
        "not_found"
    );
}

// Ported from spec/services/books/transaction_categorizer_spec.rb (merchant learning)
// and spec/models/books/merchant_mapping_spec.rb.
#[tokio::test]
async fn store_learn_lifecycle_decay_switchover_and_transactional_errors() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let editor = app.person("Ed").await;
    let c = app.company(&owner).await;

    let aws = create_contact(&app, &owner, c, "AWS").await;
    let other_vendor = create_contact(&app, &owner, c, "New Vendor").await;
    let cloud = create_account(&app, &owner, c, "5100", "Cloud Hosting", "expense").await;
    let meals = create_account(&app, &owner, c, "5200", "Meals", "expense").await;

    let alice_ref = ActorRef::person(person_id(&owner));
    let ed_ref = ActorRef::person(person_id(&editor));
    let t1 = Utc.with_ymd_and_hms(2026, 4, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 4, 2, 10, 0, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2026, 4, 3, 10, 0, 0).unwrap();

    // 1. Contact-less learning: 1 use is NOT auto-apply eligible; 2nd agreeing use IS.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let r1 = merchant_mappings::learn_from_description(
            &mut tx,
            c,
            Some("Costco Whse #001"),
            None,
            Some(cloud),
            alice_ref,
            t1,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r1.action, LearnAction::Created);
        assert_eq!(r1.mapping.normalized_merchant_name, "COSTCO WHSE");
        assert!(r1.mapping.contact_id.is_none());
        assert_eq!(r1.mapping.default_account_id, Some(cloud));
        assert_eq!(r1.mapping.use_count, 1);
        assert!(!r1.mapping.auto_apply_eligible());
        assert!(
            merchant_mappings::find_auto_apply_eligible(&mut tx, "COSTCO WHSE")
                .await
                .unwrap()
                .is_none()
        );

        let r2 = merchant_mappings::learn_from_description(
            &mut tx,
            c,
            Some("Costco Whse #002"),
            None,
            Some(cloud),
            alice_ref,
            t2,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r2.action, LearnAction::Agreed);
        assert_eq!(r2.mapping.use_count, 2);
        assert!(r2.mapping.auto_apply_eligible());
        assert!(
            merchant_mappings::find_auto_apply_eligible(&mut tx, "COSTCO WHSE")
                .await
                .unwrap()
                .is_some()
        );

        // Filling in contact on agreeing contact-less mapping works.
        let r3 = merchant_mappings::learn(&mut tx, c, "COSTCO WHSE", Some(aws), Some(cloud), ed_ref, t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r3.action, LearnAction::Agreed);
        assert_eq!(r3.mapping.contact_id, Some(aws));
        assert_eq!(r3.mapping.use_count, 3);
        assert_eq!(r3.mapping.last_used_by_name.as_deref(), Some("Ed"));

        // Split categorization (account = None) with same contact agrees and preserves default_account_id.
        let r4 = merchant_mappings::learn(&mut tx, c, "COSTCO WHSE", Some(aws), None, ed_ref, t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r4.action, LearnAction::Agreed);
        assert_eq!(r4.mapping.default_account_id, Some(cloud));
        assert_eq!(r4.mapping.use_count, 4);

        // mark_auto_applied stamps last_auto_applied_at without incrementing use_count.
        let stamped = merchant_mappings::mark_auto_applied(&mut tx, r4.mapping.id, t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stamped.last_auto_applied_at, Some(t3));
        assert_eq!(stamped.use_count, 4);

        tx.commit().await.unwrap();
    }

    // 2. Override decay and switch-over at ratio > 0.4 and overrides >= 3.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        // 3 agreeing uses.
        for _ in 0..3 {
            merchant_mappings::learn(&mut tx, c, "WIDGET LABS", Some(aws), Some(cloud), alice_ref, t1)
                .await
                .unwrap()
                .unwrap();
        }
        // 1st override -> 1/4 = 0.25, confidence = 0.5, high_override_rate = true.
        let ov1 = merchant_mappings::learn(&mut tx, c, "WIDGET LABS", Some(other_vendor), Some(meals), ed_ref, t2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ov1.action, LearnAction::Overridden);
        assert_eq!(ov1.mapping.contact_id, Some(aws));
        assert_eq!(ov1.mapping.default_account_id, Some(cloud));
        assert_eq!(ov1.mapping.override_count, 1);
        assert!((ov1.mapping.confidence_score - 0.5).abs() < 1e-12);
        assert!(ov1.mapping.high_override_rate());
        assert!(!ov1.mapping.auto_apply_eligible());
        assert_eq!(ov1.mapping.last_override_at, Some(t2));
        assert_eq!(ov1.mapping.last_override_by_name.as_deref(), Some("Ed"));

        // 2nd override -> 2/5 = 0.4, confidence = 0.2, still < 3 overrides -> no switch.
        let ov2 = merchant_mappings::learn(&mut tx, c, "WIDGET LABS", Some(other_vendor), Some(meals), ed_ref, t2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ov2.action, LearnAction::Overridden);
        assert_eq!(ov2.mapping.override_count, 2);
        assert_eq!(ov2.mapping.contact_id, Some(aws));

        // 3rd override -> 3/6 = 0.5 > 0.4 AND overrides == 3 -> switches and resets!
        let sw = merchant_mappings::learn(&mut tx, c, "WIDGET LABS", Some(other_vendor), Some(meals), ed_ref, t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sw.action, LearnAction::SwitchedOver);
        assert_eq!(sw.mapping.contact_id, Some(other_vendor));
        assert_eq!(sw.mapping.default_account_id, Some(meals));
        assert_eq!(sw.mapping.use_count, 1);
        assert_eq!(sw.mapping.override_count, 0);
        assert!((sw.mapping.confidence_score - 1.0).abs() < 1e-12);
        assert_eq!(sw.mapping.last_override_at, Some(t3));
        assert_eq!(sw.mapping.last_override_by_name.as_deref(), Some("Ed"));

        tx.commit().await.unwrap();
    }

    // 3. Aggregator merchant needs use_count >= 5 for auto-apply eligibility.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        for i in 1..=4 {
            let r = merchant_mappings::learn(&mut tx, c, "AMAZON WEB SERVICES", Some(aws), Some(cloud), alice_ref, t1)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r.mapping.use_count, i);
            assert!(!r.mapping.auto_apply_eligible());
            assert!(
                merchant_mappings::find_auto_apply_eligible(&mut tx, "AMAZON WEB SERVICES")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let r5 = merchant_mappings::learn(&mut tx, c, "AMAZON WEB SERVICES", Some(aws), Some(cloud), alice_ref, t2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r5.mapping.use_count, 5);
        assert!(r5.mapping.auto_apply_eligible());
        assert!(
            merchant_mappings::find_auto_apply_eligible(&mut tx, "AMAZON WEB SERVICES")
                .await
                .unwrap()
                .is_some()
        );
        tx.commit().await.unwrap();
    }

    // 4. Learning errors are NOT swallowed (invalid FK fails loudly).
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = merchant_mappings::learn(
            &mut tx,
            c,
            "BAD FK MERCHANT",
            Some(Uuid::now_v7()),
            Some(cloud),
            alice_ref,
            t1,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, WriteError::ForeignKeyViolation(_)),
            "expected ForeignKeyViolation, got {err:?}"
        );
    }
}

// Ported from spec/requests/api/books/transactions_suggest_spec.rb and
// spec/services/books/merchant_suggester_spec.rb.
#[tokio::test]
async fn bank_transaction_suggest_exact_fuzzy_limits_and_prefill() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let checking = create_account(&app, &owner, c, "1010", "Checking", "asset").await;
    let cloud = create_account(&app, &owner, c, "5100", "Cloud Hosting", "expense").await;
    let aws = create_contact(&app, &owner, c, "AWS").await;
    let alt = create_contact(&app, &owner, c, "AWS Alt").await;
    let sq_vendor = create_contact(&app, &owner, c, "Coffee Roaster").await;
    let pp_vendor = create_contact(&app, &owner, c, "SaaS Vendor").await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, checking).await;

    let alice_ref = ActorRef::person(person_id(&owner));
    let now = Utc.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();

    // Seed mappings via learn to get realistic use_counts.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        // Exact AWS with 23 uses.
        for _ in 0..23 {
            merchant_mappings::learn(
                &mut tx,
                c,
                "AMAZON WEB SERVICES",
                Some(aws),
                Some(cloud),
                alice_ref,
                now,
            )
            .await
            .unwrap();
        }
        // Square-stripped merchant.
        merchant_mappings::learn(
            &mut tx,
            c,
            "VINCENTS BOOKKEEPING CA",
            Some(aws),
            Some(cloud),
            alice_ref,
            now,
        )
        .await
        .unwrap();
        // Fuzzy candidates.
        for _ in 0..5 {
            merchant_mappings::learn(&mut tx, c, "AMAZON PRIME", Some(aws), Some(cloud), alice_ref, now)
                .await
                .unwrap();
        }
        for _ in 0..3 {
            merchant_mappings::learn(
                &mut tx,
                c,
                "AMAZON PRIME SUBSCRIPTION",
                Some(aws),
                Some(cloud),
                alice_ref,
                now,
            )
            .await
            .unwrap();
        }
        for _ in 0..5 {
            merchant_mappings::learn(
                &mut tx,
                c,
                "CLOUD SERVICE ALPHA",
                Some(aws),
                Some(cloud),
                alice_ref,
                now,
            )
            .await
            .unwrap();
        }
        for _ in 0..3 {
            merchant_mappings::learn(&mut tx, c, "CLOUD SERVICE BETA", Some(alt), Some(cloud), alice_ref, now)
                .await
                .unwrap();
        }
        // Aggregator with low use_count (3 < 5).
        for _ in 0..3 {
            merchant_mappings::learn(&mut tx, c, "SQUARE", Some(sq_vendor), Some(cloud), alice_ref, now)
                .await
                .unwrap();
        }
        // Aggregator with high use_count (10 >= 5).
        for _ in 0..10 {
            merchant_mappings::learn(&mut tx, c, "PAYPAL", Some(pp_vendor), Some(cloud), alice_ref, now)
                .await
                .unwrap();
        }
        // 6 fuzzy candidates for cap-at-5 test.
        for i in 0..6 {
            let v = format!("TEST MERCHANT {i}");
            for _ in 0..(10 - i) {
                merchant_mappings::learn(&mut tx, c, &v, Some(aws), Some(cloud), alice_ref, now)
                    .await
                    .unwrap();
            }
        }
        tx.commit().await.unwrap();
    }

    // 1. Exact match after normalization ("Amazon Web Services, Inc. #INV-001").
    let txn_aws = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-aws",
        "2026-03-14",
        -5000,
        Some("Amazon Web Services, Inc. #INV-001"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_aws }))
            .await,
    );
    assert_eq!(res["normalized_merchant_name"], "AMAZON WEB SERVICES");
    let suggestions = res["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0]["source"], "mapping");
    assert_eq!(suggestions[0]["contact_id"], aws.to_string());
    assert_eq!(suggestions[0]["contact_name"], "AWS");
    assert_eq!(suggestions[0]["account_id"], cloud.to_string());
    assert_eq!(suggestions[0]["account_name"], "Cloud Hosting");
    assert_eq!(suggestions[0]["use_count"], 23);
    assert_eq!(suggestions[0]["confidence"], 1.0);
    assert_eq!(res["top_suggestion"]["auto_prefill"], true);

    // 2. Square prefix & processor URL normalization hits exact mapping.
    let txn_sq_real = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-sq-real",
        "2026-03-14",
        -4200,
        Some("SQ *VINCENTS BOOKKEEPING gosq.com CA"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_sq_real }))
            .await,
    );
    assert_eq!(res["normalized_merchant_name"], "VINCENTS BOOKKEEPING CA");
    assert_eq!(res["suggestions"][0]["source"], "mapping");
    assert_eq!(res["top_suggestion"]["auto_prefill"], true);

    // 3. Unknown merchant -> empty suggestions, null top_suggestion.
    let txn_unknown = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-unk",
        "2026-03-14",
        -1200,
        Some("TOTALLY UNKNOWN MERCHANT"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_unknown }))
            .await,
    );
    assert!(res["suggestions"].as_array().unwrap().is_empty());
    assert!(res["top_suggestion"].is_null());

    // 4. Multi-token query with only 1 overlapping token does NOT fuzzy-match.
    let txn_one_overlap = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-1tok",
        "2026-03-14",
        -1500,
        Some("AMAZON MARKETPLACE"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_one_overlap }))
            .await,
    );
    assert!(res["suggestions"].as_array().unwrap().is_empty());

    // 5. Multi-token query with 2+ overlapping tokens fuzzy-matches both PRIME entries.
    let txn_two_overlap = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-2tok",
        "2026-03-14",
        -1500,
        Some("AMAZON PRIME PURCHASE"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_two_overlap }))
            .await,
    );
    let fuzzy = res["suggestions"].as_array().unwrap();
    assert_eq!(fuzzy.len(), 2);
    assert!(fuzzy.iter().all(|s| s["source"] == "fuzzy"));
    assert!(fuzzy.iter().all(|s| s["confidence"] == 0.5));

    // 6. Two fuzzy matches with equal confidence -> auto_prefill false.
    let txn_tie = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-tie",
        "2026-03-14",
        -1500,
        Some("CLOUD SERVICE GAMMA"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_tie }))
            .await,
    );
    assert_eq!(res["suggestions"].as_array().unwrap().len(), 2);
    assert_eq!(res["top_suggestion"]["auto_prefill"], false);

    // 7. Aggregator with low use_count -> auto_prefill false; high use_count -> true.
    let txn_sq = insert_txn(&app, c, conn_id, feed_id, "ext-sq", "2026-03-14", -800, Some("Square")).await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_sq }))
            .await,
    );
    assert_eq!(res["top_suggestion"]["contact_id"], sq_vendor.to_string());
    assert_eq!(res["top_suggestion"]["auto_prefill"], false);

    let txn_pp = insert_txn(&app, c, conn_id, feed_id, "ext-pp", "2026-03-14", -800, Some("PayPal")).await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_pp }))
            .await,
    );
    assert_eq!(res["top_suggestion"]["contact_id"], pp_vendor.to_string());
    assert_eq!(res["top_suggestion"]["auto_prefill"], true);

    // 8. Caps results at 5.
    let txn_cap = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ext-cap",
        "2026-03-14",
        -800,
        Some("TEST MERCHANT"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_cap }))
            .await,
    );
    assert_eq!(res["suggestions"].as_array().unwrap().len(), 5);

    // 9. Unknown transaction id returns not_found.
    assert_eq!(
        code(
            app.run(&owner, c, "bank_transaction.suggest", json!({ "id": Uuid::now_v7() }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn contact_merge_reassigns_merchant_mappings_and_contact_delete_guards_them() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let survivor = create_contact(&app, &owner, c, "Acme Supplies").await;
    let duplicate = create_contact(&app, &owner, c, "Acme Supplies Inc").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "merchant_mapping.create",
            json!({
                "normalized_merchant_name": "ACME SUPPLIES",
                "contact_id": duplicate,
            }),
        )
        .await,
    );
    let mapping_id = id_of(&created, "merchant_mapping");

    // Deleting a contact referenced by a merchant mapping is refused with contact_in_use.
    assert_eq!(
        code(
            app.preview(&owner, c, "contact.delete", json!({ "id": duplicate }))
                .await
        ),
        "contact_in_use"
    );

    // Merging duplicate into survivor moves the merchant mapping to survivor.
    let merged = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "contact.merge",
            json!({
                "survivor_contact_id": survivor,
                "merged_contact_id": duplicate,
            }),
        )
        .await,
    );
    assert_eq!(merged["moves"]["merchant_mappings"], 1);

    let after = TestApp::ok(
        app.run(&owner, c, "merchant_mapping.get", json!({ "id": mapping_id }))
            .await,
    );
    assert_eq!(after["merchant_mapping"]["contact_id"], survivor.to_string());
    assert_eq!(after["merchant_mapping"]["contact_name"], "Acme Supplies");
}

#[tokio::test]
async fn categorizing_a_row_learns_merchant_memory() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let bank = create_account(&app, &owner, c, "1010", "Checking", "asset").await;
    let hosting = create_account(&app, &owner, c, "5100", "Cloud Hosting", "expense").await;
    let vendor = create_contact(&app, &owner, c, "Cloud Vendor").await;
    app.open_books(&owner, c, "2026-01-01").await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, bank).await;

    let first = insert_txn(&app, c, conn, feed, "m1", "2026-03-10", -4_200, Some("SQ *CLOUDCO LLC")).await;
    let second = insert_txn(&app, c, conn, feed, "m2", "2026-03-12", -4_200, Some("CLOUDCO INC")).await;

    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.categorize",
            json!({ "id": first, "account_id": hosting, "contact_id": vendor }),
        )
        .await,
    );
    let listed = TestApp::ok(app.run(&owner, c, "merchant_mapping.list", empty()).await);
    let mappings = listed["merchant_mappings"].as_array().unwrap();
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0]["normalized_merchant_name"], "CLOUDCO");
    assert_eq!(mappings[0]["contact_id"], vendor.to_string());
    assert_eq!(mappings[0]["default_account_id"], hosting.to_string());
    assert_eq!(mappings[0]["use_count"], 1);

    // The same merchant under another processor/suffix agrees and counts up.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.categorize",
            json!({ "id": second, "account_id": hosting }),
        )
        .await,
    );
    let listed = TestApp::ok(app.run(&owner, c, "merchant_mapping.list", empty()).await);
    assert_eq!(listed["merchant_mappings"].as_array().unwrap().len(), 1);
    assert_eq!(listed["merchant_mappings"][0]["use_count"], 2);
}

// Ported from spec/services/books/merchant_suggester_spec.rb (rule layer,
// priority ordering, auto_prefill interactions, and company isolation).
#[tokio::test]
async fn bank_transaction_suggest_rule_layer_priority_prefill_and_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let other_owner = app.person("Bob").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&other_owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let checking = create_account(&app, &owner, c, "1010", "Checking", "asset").await;
    let cloud = create_account(&app, &owner, c, "5100", "Cloud Hosting", "expense").await;
    let software = create_account(&app, &owner, c, "5200", "Software", "expense").await;
    let other_expense = create_account(&app, &other_owner, other_c, "5100", "Other Expense", "expense").await;

    let aws_mapping_contact = create_contact(&app, &owner, c, "AWS").await;
    let rule_contact = create_contact(&app, &owner, c, "AWS Rule").await;
    let rule_contact_2 = create_contact(&app, &owner, c, "Cloud Alt Rule").await;
    let fuzzy_contact = create_contact(&app, &owner, c, "Cloud Fuzzy").await;
    let other_contact = create_contact(&app, &other_owner, other_c, "Other Vendor").await;

    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, checking).await;
    let alice_ref = ActorRef::person(person_id(&owner));
    let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();

    // Seed exact mapping for AMAZON WEB SERVICES and fuzzy mapping for CLOUD HOSTING SERVICES.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        for _ in 0..10 {
            merchant_mappings::learn(
                &mut tx,
                c,
                "AMAZON WEB SERVICES",
                Some(aws_mapping_contact),
                Some(cloud),
                alice_ref,
                now,
            )
            .await
            .unwrap();
        }
        for _ in 0..3 {
            merchant_mappings::learn(
                &mut tx,
                c,
                "CLOUD HOSTING SERVICES",
                Some(fuzzy_contact),
                Some(cloud),
                alice_ref,
                now,
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    // Active rule with contact (auto_apply: false still participates in suggest!).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Amazon rule",
                "description_pattern": "amazon",
                "rule_action": "categorize",
                "category_account_id": cloud,
                "contact_id": rule_contact,
                "active": true,
                "auto_apply": false
            }),
        )
        .await,
    );
    // Active rule with contact for cloud hosting (beats fuzzy by 0.9 - 0.5 = 0.4 >= 0.3).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Cloud hosting rule",
                "description_pattern": "cloud hosting",
                "rule_action": "categorize",
                "category_account_id": cloud,
                "contact_id": rule_contact,
                "active": true
            }),
        )
        .await,
    );
    // Two overlapping active rules with contacts -> tie at 0.9 -> auto_prefill: false.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Tie rule A",
                "description_pattern": "duel",
                "rule_action": "categorize",
                "category_account_id": cloud,
                "contact_id": rule_contact,
                "active": true
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Tie rule B",
                "description_pattern": "duel vendor",
                "rule_action": "categorize",
                "category_account_id": software,
                "contact_id": rule_contact_2,
                "active": true
            }),
        )
        .await,
    );
    // Inactive rule with contact -> must NOT be suggested.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Inactive rule",
                "description_pattern": "dormant",
                "rule_action": "categorize",
                "category_account_id": cloud,
                "contact_id": rule_contact,
                "active": false
            }),
        )
        .await,
    );
    // Active rule WITHOUT a contact -> must NOT be suggested.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "No-contact rule",
                "description_pattern": "contactless",
                "rule_action": "categorize",
                "category_account_id": cloud,
                "active": true
            }),
        )
        .await,
    );
    // Active rule in OTHER company -> must NOT leak via RLS.
    TestApp::ok(
        app.run(
            &other_owner,
            other_c,
            "rule.create",
            json!({
                "name": "Other company rule",
                "description_pattern": "crosscompany",
                "rule_action": "categorize",
                "category_account_id": other_expense,
                "contact_id": other_contact,
                "active": true
            }),
        )
        .await,
    );

    // 1. Exact mapping beats rule: mapping first, rule second, auto_prefill true.
    let txn_exact_and_rule = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "r-1",
        "2026-03-14",
        -5_000,
        Some("Amazon Web Services"),
    )
    .await;
    let res = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.suggest",
            json!({ "id": txn_exact_and_rule }),
        )
        .await,
    );
    let suggs = res["suggestions"].as_array().unwrap();
    assert_eq!(suggs.len(), 2);
    assert_eq!(suggs[0]["source"], "mapping");
    assert_eq!(suggs[0]["contact_id"], aws_mapping_contact.to_string());
    assert_eq!(suggs[1]["source"], "rule");
    assert_eq!(suggs[1]["contact_id"], rule_contact.to_string());
    assert_eq!(suggs[1]["contact_name"], "AWS Rule");
    assert_eq!(suggs[1]["account_id"], cloud.to_string());
    assert_eq!(suggs[1]["account_name"], "Cloud Hosting");
    assert_eq!(suggs[1]["confidence"], 0.9);
    assert_eq!(res["top_suggestion"]["source"], "mapping");
    assert_eq!(res["top_suggestion"]["auto_prefill"], true);

    // 2. Rule (0.9) beats fuzzy (0.5) by margin 0.4 >= 0.3 -> auto_prefill true.
    let txn_rule_vs_fuzzy = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "r-2",
        "2026-03-14",
        -3_200,
        Some("Cloud Hosting Payment"),
    )
    .await;
    let res = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.suggest",
            json!({ "id": txn_rule_vs_fuzzy }),
        )
        .await,
    );
    let suggs = res["suggestions"].as_array().unwrap();
    assert_eq!(suggs.len(), 2);
    assert_eq!(suggs[0]["source"], "rule");
    assert_eq!(suggs[0]["confidence"], 0.9);
    assert_eq!(suggs[1]["source"], "fuzzy");
    assert_eq!(suggs[1]["confidence"], 0.5);
    assert_eq!(res["top_suggestion"]["source"], "rule");
    assert_eq!(res["top_suggestion"]["auto_prefill"], true);

    // 3. Aggregator merchant with ONLY a rule match -> auto_prefill false.
    let txn_agg_rule = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "r-3",
        "2026-03-14",
        -2_000,
        Some("AMAZON MARKETPLACE"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_agg_rule }))
            .await,
    );
    let suggs = res["suggestions"].as_array().unwrap();
    assert_eq!(suggs.len(), 1);
    assert_eq!(suggs[0]["source"], "rule");
    assert_eq!(res["top_suggestion"]["auto_prefill"], false);

    // 4. Two competing rules (both 0.9) -> margin 0 -> auto_prefill false.
    let txn_tie_rules = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "r-4",
        "2026-03-14",
        -1_000,
        Some("DUEL VENDOR CHARGE"),
    )
    .await;
    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.suggest", json!({ "id": txn_tie_rules }))
            .await,
    );
    assert_eq!(res["suggestions"].as_array().unwrap().len(), 2);
    assert_eq!(res["top_suggestion"]["auto_prefill"], false);

    // 5. Inactive rule, rule without contact, and other-company rule produce zero suggestions.
    for (ext, desc) in [
        ("r-5", "DORMANT SUBSCRIPTION"),
        ("r-6", "CONTACTLESS CHARGE"),
        ("r-7", "CROSSCOMPANY VENDOR"),
    ] {
        let tid = insert_txn(&app, c, conn_id, feed_id, ext, "2026-03-14", -500, Some(desc)).await;
        let res = TestApp::ok(
            app.run(&owner, c, "bank_transaction.suggest", json!({ "id": tid }))
                .await,
        );
        assert!(
            res["suggestions"].as_array().unwrap().is_empty(),
            "expected no suggestions for {desc}, got {res}"
        );
        assert!(res["top_suggestion"].is_null());
    }
}

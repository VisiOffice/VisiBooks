mod common;

use std::sync::Arc;

use common::{TestApp, code, empty};
use serde_json::{Value, json};
use sqlx::Row;
use tokio::sync::Barrier;
use uuid::Uuid;
use visibooks_domain::connection::{FeedAccountKind, MercuryCredentials, Provider, ProviderCredentials};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::provider::{FakeProviderAdapter, ProviderAccount, ProviderRegistry};
use visibooks_store::connections;

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

fn with_fake_adapter(app: &mut TestApp, adapter: Arc<FakeProviderAdapter>) {
    let mut reg = (*app.state.providers).clone();
    reg = reg.with_adapter(adapter);
    app.state.providers = Arc::new(reg);
}

#[tokio::test]
async fn csv_connection_creates_once_per_company_and_maps_kinds_from_sub_type() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    let checking = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Operating Checking", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Corporate Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Office Supplies", "account_type": "expense" }),
    )
    .await;

    // Default name is "CSV Import" when omitted.
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking] }),
        )
        .await,
    );
    let conn = &created["connection"];
    assert_eq!(conn["name"], "CSV Import");
    assert_eq!(conn["provider"], "csv");
    assert_eq!(conn["status"], "active");
    assert_eq!(conn["features"], json!({ "feed": true }));
    assert_eq!(conn["feed_accounts_count"], 1);
    assert_eq!(conn["account_ids"], json!([checking]));
    let fa0 = &conn["feed_accounts"][0];
    assert_eq!(fa0["external_account_id"], format!("csv_{checking}"));
    assert_eq!(fa0["kind"], "bank");
    assert_eq!(fa0["currency"], "USD");
    assert_eq!(fa0["account_id"], checking.to_string());

    // Calling again with a credit card GL account reuses the SAME CSV connection.
    let second = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking, card] }),
        )
        .await,
    );
    assert_eq!(second["connection"]["id"], conn["id"]);
    assert_eq!(second["connection"]["feed_accounts_count"], 2);
    let feeds = second["connection"]["feed_accounts"].as_array().unwrap();
    let card_feed = feeds
        .iter()
        .find(|f| f["account_id"] == card.to_string())
        .expect("card feed present");
    assert_eq!(card_feed["external_account_id"], format!("csv_{card}"));
    assert_eq!(card_feed["kind"], "credit_card");

    // Re-running with already-attached accounts changes nothing.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "connection.create",
                json!({ "provider": "csv", "account_ids": [checking, card] }),
            )
            .await
        ),
        "no_change"
    );

    // Expense GL account is refused (bank feed requires asset).
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "connection.create",
                json!({ "provider": "csv", "account_ids": [expense] }),
            )
            .await
        ),
        "feed_account_type_mismatch"
    );
}

#[tokio::test]
async fn external_providers_return_provider_not_available_by_default() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    for (provider, creds) in [
        ("stripe_fc", json!(null)),
        ("mercury", json!({ "api_key": "fake-mercury-key" })),
        (
            "ramp",
            json!({ "client_id": "fake-ramp-id", "client_secret": "fake-ramp-secret" }),
        ),
        ("stripe_balance", json!({ "api_key": "fake-stripe-key" })),
    ] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "connection.create",
                    json!({
                        "provider": provider,
                        "name": format!("Test {provider}"),
                        "credentials": creds,
                    }),
                )
                .await
            ),
            "provider_not_available",
            "expected provider_not_available for {provider}"
        );
    }

    // Legacy retired providers are rejected at schema/deserialization level.
    for retired in ["plaid", "teller", "rentvine"] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "connection.create",
                    json!({ "provider": retired, "name": "Legacy" }),
                )
                .await
            ),
            "invalid_input"
        );
    }
}

#[tokio::test]
async fn list_get_features_rls_and_delete_lifecycle() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company_a = app.company(&alice).await;
    let company_b = app.company(&alice).await;

    let checking_a = create_account(
        &app,
        &alice,
        company_a,
        json!({ "name": "A Checking", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let checking_b = create_account(
        &app,
        &alice,
        company_b,
        json!({ "name": "B Checking", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    let ca = TestApp::ok(
        app.run(
            &alice,
            company_a,
            "connection.create",
            json!({ "provider": "csv", "name": "Company A CSV", "account_ids": [checking_a] }),
        )
        .await,
    );
    let conn_a_id = Uuid::parse_str(ca["connection"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &alice,
            company_b,
            "connection.create",
            json!({ "provider": "csv", "name": "Company B CSV", "account_ids": [checking_b] }),
        )
        .await,
    );

    // Company A sees only its own connection and account_ids.
    let list_a = TestApp::ok(app.run(&alice, company_a, "connection.list", empty()).await);
    let conns_a = list_a["connections"].as_array().unwrap();
    assert_eq!(conns_a.len(), 1);
    assert_eq!(conns_a[0]["name"], "Company A CSV");
    assert_eq!(conns_a[0]["account_ids"], json!([checking_a]));

    // Company B cannot get or delete Company A's connection.
    assert_eq!(
        code(
            app.run(&alice, company_b, "connection.get", json!({ "id": conn_a_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(&alice, company_b, "connection.delete", json!({ "id": conn_a_id }))
                .await
        ),
        "not_found"
    );

    // Unscoped queries see zero rows on all three company-scoped tables (forced RLS).
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    for table in ["connections", "connection_credentials", "feed_accounts"] {
        let sql = format!("SELECT count(*) AS n FROM {table}");
        let n: i64 = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_one(&mut *unscoped)
            .await
            .unwrap()
            .get("n");
        assert_eq!(n, 0, "forced RLS failed on {table}");
    }
    unscoped.rollback().await.unwrap();

    // Update features merges rather than replaces.
    let updated = TestApp::ok(
        app.run(
            &alice,
            company_a,
            "connection.update_features",
            json!({ "id": conn_a_id, "features": { "statements": true } }),
        )
        .await,
    );
    assert_eq!(
        updated["connection"]["features"],
        json!({ "feed": true, "statements": true })
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                company_a,
                "connection.update_features",
                json!({ "id": conn_a_id, "features": { "statements": true } }),
            )
            .await
        ),
        "no_change"
    );

    // Delete requires confirmation (Confirmed risk tier).
    assert_eq!(
        code(
            app.run(&alice, company_a, "connection.delete", json!({ "id": conn_a_id }))
                .await
        ),
        "needs_confirmation"
    );
    let del = TestApp::ok(
        app.confirm(&alice, company_a, "connection.delete", json!({ "id": conn_a_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(
            app.run(&alice, company_a, "connection.get", json!({ "id": conn_a_id }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn mercury_create_encrypts_credentials_and_rotates_with_verification_and_audit() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let fake = Arc::new(FakeProviderAdapter::new(Provider::Mercury));
    fake.set_accounts(vec![
        ProviderAccount {
            external_account_id: "merc_acct_checking_1".into(),
            name: "Mercury Checking".into(),
            kind: FeedAccountKind::Bank,
            mask: Some("4321".into()),
            currency: "USD".into(),
        },
        ProviderAccount {
            external_account_id: "merc_acct_card_1".into(),
            name: "Mercury Credit".into(),
            kind: FeedAccountKind::CreditCard,
            mask: Some("9876".into()),
            currency: "USD".into(),
        },
    ]);
    with_fake_adapter(&mut app, fake.clone());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    // Create Mercury connection with fake credentials and auto-minted GL accounts.
    // Client-supplied mask/kind are ignored in favor of provider metadata.
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({
                "provider": "mercury",
                "name": "Mercury Primary",
                "external_ref": "   ",
                "credentials": {
                    "api_key": "fake-old-token",
                    "base_url": "https://sandbox.example.test",
                    "webhook_id": "wh_fake_123",
                    "webhook_secret": "fake-wh-shh"
                },
                "external_accounts": [
                    {
                        "external_account_id": "merc_acct_checking_1",
                        "mask": "0000",
                        "kind": "credit_card"
                    },
                    {
                        "external_account_id": "merc_acct_card_1"
                    }
                ]
            }),
        )
        .await,
    );

    // Response never echoes credentials.
    let resp_str = created.to_string();
    assert!(!resp_str.contains("fake-old-token"));
    assert!(!resp_str.contains("fake-wh-shh"));
    assert!(!resp_str.contains("wh_fake_123"));

    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();
    // Blank external_ref stored as NULL.
    assert!(created["connection"]["external_ref"].is_null());
    // Auto-minted 2 GL accounts (asset/cash and liability/credit_card).
    assert_eq!(created["created_accounts"].as_array().unwrap().len(), 2);

    // Provider mask and kind won over client metadata.
    let feeds = created["connection"]["feed_accounts"].as_array().unwrap();
    let checking_feed = feeds
        .iter()
        .find(|f| f["external_account_id"] == "merc_acct_checking_1")
        .unwrap();
    assert_eq!(checking_feed["mask"], "4321");
    assert_eq!(checking_feed["kind"], "bank");

    // Verify ciphertext in Postgres is encrypted (contains no plaintext secret).
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let blob = connections::get_credentials_ciphertext(&mut tx, conn_id)
            .await
            .unwrap()
            .expect("ciphertext stored");
        assert!(!blob.windows("fake-old-token".len()).any(|w| w == b"fake-old-token"));
        assert!(!blob.windows("fake-wh-shh".len()).any(|w| w == b"fake-wh-shh"));
        let decrypted = app.state.credential_cipher.decrypt(company, conn_id, &blob).unwrap();
        assert_eq!(
            decrypted,
            ProviderCredentials::Mercury(MercuryCredentials {
                api_key: "fake-old-token".into(),
                base_url: Some("https://sandbox.example.test".into()),
                webhook_id: Some("wh_fake_123".into()),
                webhook_secret: Some("fake-wh-shh".into()),
            })
        );
        // Simulate an error status so we can verify rotation resets status to active.
        sqlx::query("UPDATE connections SET status = 'error', last_error = '401 unauthorized' WHERE id = $1")
            .bind(conn_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Verification failure keeps old credentials and returns actionable detail.
    fake.reject_credentials("403: readWriteTokenRequired");
    let err = app
        .run(
            &owner,
            company,
            "connection.rotate_credentials",
            json!({ "id": conn_id, "credentials": { "api_key": "fake-bad-token" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "provider_credentials_rejected");
    assert!(err.to_string().contains("readWriteTokenRequired"));
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let blob = connections::get_credentials_ciphertext(&mut tx, conn_id)
            .await
            .unwrap()
            .unwrap();
        let decrypted = app.state.credential_cipher.decrypt(company, conn_id, &blob).unwrap();
        let ProviderCredentials::Mercury(m) = decrypted else {
            panic!("expected mercury creds");
        };
        assert_eq!(m.api_key, "fake-old-token");
        tx.rollback().await.unwrap();
    }

    // Blank credential rejected rather than blanking the working key.
    fake.accept_credentials();
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "connection.rotate_credentials",
                json!({ "id": conn_id, "credentials": { "api_key": "   " } }),
            )
            .await
        ),
        "blank_credential_field"
    );

    // Valid rotation merges api_key, preserves webhook_id/webhook_secret/base_url,
    // resets status to active, never echoes secret, and logs field names only.
    let rotated = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.rotate_credentials",
            json!({ "id": conn_id, "credentials": { "api_key": "fake-new-token" } }),
        )
        .await,
    );
    let rotated_str = rotated.to_string();
    assert!(!rotated_str.contains("fake-new-token"));
    assert!(!rotated_str.contains("fake-wh-shh"));
    assert_eq!(rotated["verified"], true);
    assert_eq!(rotated["rotated_fields"], json!(["api_key"]));
    assert_eq!(rotated["connection"]["status"], "active");
    assert!(rotated["connection"]["last_error"].is_null());
    assert_eq!(rotated["connection"]["feed_accounts_count"], 2);

    // Decrypted credentials show api_key updated while webhook fields survived.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let blob = connections::get_credentials_ciphertext(&mut tx, conn_id)
            .await
            .unwrap()
            .unwrap();
        let decrypted = app.state.credential_cipher.decrypt(company, conn_id, &blob).unwrap();
        assert_eq!(
            decrypted,
            ProviderCredentials::Mercury(MercuryCredentials {
                api_key: "fake-new-token".into(),
                base_url: Some("https://sandbox.example.test".into()),
                webhook_id: Some("wh_fake_123".into()),
                webhook_secret: Some("fake-wh-shh".into()),
            })
        );
        tx.rollback().await.unwrap();
    }

    // Event log lists rotated field NAMES only, never secret values.
    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    let rot_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "connection.credentials_rotated")
        .expect("rotation event logged");
    assert_eq!(rot_event["payload"]["fields"], json!(["api_key"]));
    assert_eq!(rot_event["payload"]["verified"], true);
    assert!(!events.to_string().contains("fake-new-token"));
    assert!(!events.to_string().contains("fake-old-token"));
    assert!(!events.to_string().contains("fake-wh-shh"));
}

#[tokio::test]
async fn feed_account_map_enforces_company_ownership_kind_and_posted_history_policy() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let other_company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let cash1 = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Cash 1", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let cash2 = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Cash 2", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        company,
        json!({ "name": "Sales", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let foreign_cash = create_account(
        &app,
        &owner,
        other_company,
        json!({ "name": "Foreign Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [cash1] }),
        )
        .await,
    );
    let feed_id = Uuid::parse_str(created["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    // Missing account_id field rejected.
    assert_eq!(
        code(
            app.run(&owner, company, "feed_account.map", json!({ "id": feed_id }))
                .await
        ),
        "invalid_input"
    );
    // No-op rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": cash1 }),
            )
            .await
        ),
        "no_change"
    );
    // Foreign company's GL account rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": foreign_cash }),
            )
            .await
        ),
        "account_not_found"
    );
    // Incompatible account type (bank -> liability) rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": card }),
            )
            .await
        ),
        "feed_account_type_mismatch"
    );

    // Draft journal entry on cash1 does NOT count as posted history -> remap allowed without force.
    let draft = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "memo": "Draft receipt",
                "lines": [
                    { "account_id": cash1, "side": "debit", "amount": 5000 },
                    { "account_id": revenue, "side": "credit", "amount": 5000 }
                ]
            }),
        )
        .await,
    );
    let entry_id = Uuid::parse_str(draft["journal_entry"]["id"].as_str().unwrap()).unwrap();

    // Unmap and remap back while still draft -> succeeds without force.
    let unmapped = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_account.map",
            json!({ "id": feed_id, "account_id": null }),
        )
        .await,
    );
    assert!(unmapped["feed_account"]["account_id"].is_null());

    TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_account.map",
            json!({ "id": feed_id, "account_id": cash1 }),
        )
        .await,
    );

    // Post the journal entry so cash1 now has posted lines.
    TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": entry_id }))
            .await,
    );

    // Now remapping OR unmapping without force is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": cash2 }),
            )
            .await
        ),
        "feed_account_has_posted_history"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": null }),
            )
            .await
        ),
        "feed_account_has_posted_history"
    );

    // force: true without reason or with blank reason is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": cash2, "force": true }),
            )
            .await
        ),
        "remap_reason_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "feed_account.map",
                json!({ "id": feed_id, "account_id": cash2, "force": true, "reason": "   " }),
            )
            .await
        ),
        "remap_reason_required"
    );

    // force: true WITH a non-empty reason succeeds and records reason in event log.
    let forced = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_account.map",
            json!({
                "id": feed_id,
                "account_id": cash2,
                "force": true,
                "reason": "Moving feed after bank account migration"
            }),
        )
        .await,
    );
    assert_eq!(forced["feed_account"]["account_id"], cash2.to_string());

    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    let map_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "feed_account.mapped" && e["payload"]["forced"] == true)
        .expect("forced remap event logged");
    assert_eq!(
        map_event["payload"]["reason"],
        "Moving feed after bank account migration"
    );
    assert_eq!(map_event["payload"]["from_account_id"], cash1.to_string());
    assert_eq!(map_event["payload"]["to_account_id"], cash2.to_string());
}

#[tokio::test]
async fn global_uniqueness_blocks_concurrent_cross_company_links_and_frees_on_delete() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let ext_id = format!("fca_concurrent_{}", Uuid::new_v4().simple());
    let fake = Arc::new(FakeProviderAdapter::new(Provider::StripeFc));
    fake.set_accounts(vec![ProviderAccount {
        external_account_id: ext_id.clone(),
        name: "Fixture Checking".into(),
        kind: FeedAccountKind::Bank,
        mask: Some("1234".into()),
        currency: "USD".into(),
    }]);
    with_fake_adapter(&mut app, fake);

    let owner_a = app.person("Alice Owner").await;
    let owner_b = app.person("Bob Owner").await;
    let company_a = app.company(&owner_a).await;
    let company_b = app.company(&owner_b).await;

    let state = app.state.clone();
    let barrier = Arc::new(Barrier::new(2));

    let run_one = |actor: visibooks_server::Actor, company: Uuid, ext: String| {
        let state = state.clone();
        let barrier = barrier.clone();
        async move {
            barrier.wait().await;
            visibooks_server::commands::run(
                &state,
                &actor,
                company,
                "connection.create",
                json!({
                    "provider": "stripe_fc",
                    "name": "Fixture Bank",
                    "external_accounts": [{ "external_account_id": ext }]
                }),
                visibooks_server::commands::Mode::Commit { confirm_token: None },
            )
            .await
        }
    };

    let (res_a, res_b) = tokio::join!(
        run_one(owner_a.clone(), company_a, ext_id.clone()),
        run_one(owner_b.clone(), company_b, ext_id.clone()),
    );

    let (winner_actor, winner_company, winner_val, loser_err) = match (res_a, res_b) {
        (Ok(v), Err(e)) => (owner_a.clone(), company_a, v, e),
        (Err(e), Ok(v)) => (owner_b.clone(), company_b, v, e),
        (Ok(_), Ok(_)) => panic!("both concurrent companies linked the same external_account_id!"),
        (Err(e1), Err(e2)) => panic!("both concurrent attempts failed: {e1} / {e2}"),
    };

    assert_eq!(loser_err.code(), "external_account_already_linked");
    // Error never discloses the winning company or owner.
    assert!(!loser_err.to_string().contains("Alice"));
    assert!(!loser_err.to_string().contains("Bob"));
    assert!(!loser_err.to_string().contains(&winner_company.to_string()));

    // Exactly one link exists globally.
    let link_count: i64 = sqlx::query(
        "SELECT count(*) AS n FROM feed_account_links WHERE provider = 'stripe_fc' AND external_account_id = $1",
    )
    .bind(&ext_id)
    .fetch_one(app.store.pool())
    .await
    .unwrap()
    .get("n");
    assert_eq!(link_count, 1);

    // Deleting the winning connection cascades and frees the external_account_id.
    let winner_conn_id = Uuid::parse_str(winner_val["connection"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &winner_actor,
            winner_company,
            "connection.delete",
            json!({ "id": winner_conn_id }),
        )
        .await,
    );

    let remaining: i64 = sqlx::query(
        "SELECT count(*) AS n FROM feed_account_links WHERE provider = 'stripe_fc' AND external_account_id = $1",
    )
    .bind(&ext_id)
    .fetch_one(app.store.pool())
    .await
    .unwrap()
    .get("n");
    assert_eq!(remaining, 0);

    // Now the other company can link it cleanly.
    let other_company = if winner_company == company_a {
        company_b
    } else {
        company_a
    };
    let other_actor = if winner_company == company_a { owner_b } else { owner_a };
    TestApp::ok(
        app.run(
            &other_actor,
            other_company,
            "connection.create",
            json!({
                "provider": "stripe_fc",
                "name": "Fixture Bank",
                "external_accounts": [{ "external_account_id": ext_id }]
            }),
        )
        .await,
    );
}

#[tokio::test]
async fn permissions_and_person_only_are_enforced_for_connections() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let company = app.company(&owner).await;

    app.grant(company, &admin, Role::Admin).await;
    app.grant(company, &accountant, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // Admin can create a CSV connection.
    let created = TestApp::ok(
        app.run(&admin, company, "connection.create", json!({ "provider": "csv" }))
            .await,
    );
    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();

    // Viewer, Accountant, and Read-scoped Agent can list and get.
    for actor in [&viewer, &accountant, &agent] {
        TestApp::ok(app.run(actor, company, "connection.list", empty()).await);
        TestApp::ok(
            app.run(actor, company, "connection.get", json!({ "id": conn_id }))
                .await,
        );
    }

    // Viewer and Accountant cannot write (Admin required).
    for actor in [&viewer, &accountant] {
        assert_eq!(
            code(
                app.run(actor, company, "connection.create", json!({ "provider": "csv" }))
                    .await
            ),
            "forbidden"
        );
        assert_eq!(
            code(
                app.run(
                    actor,
                    company,
                    "connection.update_features",
                    json!({ "id": conn_id, "features": { "feed": false } }),
                )
                .await
            ),
            "forbidden"
        );
        assert_eq!(
            code(
                app.preview(actor, company, "connection.delete", json!({ "id": conn_id }))
                    .await
            ),
            "forbidden"
        );
    }

    // Agents are refused person_only on all connection writes.
    assert_eq!(
        code(
            app.run(&agent, company, "connection.create", json!({ "provider": "csv" }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "connection.update_features",
                json!({ "id": conn_id, "features": { "feed": false } }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "feed_account.map",
                json!({ "id": Uuid::new_v4(), "account_id": null }),
            )
            .await
        ),
        "person_only"
    );

    // Also verify default ProviderRegistry only has csv.
    let reg = ProviderRegistry::default();
    assert!(reg.get(Provider::Csv).is_ok());
    assert!(reg.get(Provider::StripeFc).is_err());
    assert!(reg.get(Provider::Mercury).is_err());
    assert!(reg.get(Provider::Ramp).is_err());
    assert!(reg.get(Provider::StripeBalance).is_err());
}

#[tokio::test]
async fn external_ref_uniqueness_and_db_account_type_guard() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let ramp_fake = Arc::new(FakeProviderAdapter::new(Provider::Ramp));
    let sb_fake = Arc::new(FakeProviderAdapter::new(Provider::StripeBalance));
    with_fake_adapter(&mut app, ramp_fake);
    with_fake_adapter(&mut app, sb_fake);

    let owner = app.person("Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;

    // Two connections with blank/null external_ref in the same company do NOT collide.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "connection.create",
            json!({
                "provider": "ramp",
                "name": "Ramp 1",
                "external_ref": "   ",
                "credentials": { "client_id": "fake-ramp-id-1", "client_secret": "fake-ramp-sec-1" }
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "connection.create",
            json!({
                "provider": "stripe_balance",
                "name": "Stripe Bal 1",
                "external_ref": "",
                "credentials": { "api_key": "fake-sb-key-1" }
            }),
        )
        .await,
    );

    // Non-blank external_ref is unique per company, but allowed in a different company.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "connection.create",
            json!({
                "provider": "ramp",
                "name": "Ramp Ref A",
                "external_ref": "org_123",
                "credentials": { "client_id": "fake-ramp-id-2", "client_secret": "fake-ramp-sec-2" }
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "connection.create",
                json!({
                    "provider": "ramp",
                    "name": "Ramp Ref Dup",
                    "external_ref": "org_123",
                    "credentials": { "client_id": "fake-ramp-id-3", "client_secret": "fake-ramp-sec-3" }
                }),
            )
            .await
        ),
        "duplicate_external_ref"
    );
    TestApp::ok(
        app.run(
            &owner,
            company_b,
            "connection.create",
            json!({
                "provider": "ramp",
                "name": "Ramp Ref B",
                "external_ref": "org_123",
                "credentials": { "client_id": "fake-ramp-id-4", "client_secret": "fake-ramp-sec-4" }
            }),
        )
        .await,
    );

    // DB trigger prevents changing a mapped GL account's type to an incompatible type.
    let cash = create_account(
        &app,
        &owner,
        company_a,
        json!({ "name": "Mapped Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [cash] }),
        )
        .await,
    );
    let mut tx = app.store.begin(company_a).await.unwrap();
    let err = sqlx::query("UPDATE accounts SET account_type = 'expense', sub_type = NULL WHERE id = $1")
        .bind(cash)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("incompatible feed account"),
        "expected feed_accounts_kind_account_type trigger error, got: {err}"
    );
    tx.rollback().await.unwrap();
}

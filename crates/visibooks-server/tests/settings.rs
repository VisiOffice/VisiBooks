mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use visibooks_domain::commands::{CommandSpec, NO_INPUT, RiskTier};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::settings::{DEFAULT_INBOX_DOMAIN, parse_inbox_token};
use visibooks_server::commands::CommandError;
use visibooks_server::commands::{self, Mode};
use visibooks_store::settings as store_settings;

const TEST_AGENT_WRITE_SPEC: CommandSpec = CommandSpec {
    name: "test_agent.write",
    summary: "Synthetic non-read agent command used to verify the dispatcher pause check.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Prepare,
    input_schema: NO_INPUT,
};

#[tokio::test]
async fn settings_get_returns_defaults_without_creating_a_row() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read]).await;

    for actor in [&owner, &viewer, &agent] {
        let res = TestApp::ok(app.run(actor, c, "settings.get", empty()).await);
        assert_eq!(
            res["settings"],
            json!({
                "default_basis": "accrual",
                "books_kept_elsewhere": false,
                "ai_enabled": false,
                "ai_categorization_enabled": false,
                "ai_narratives_enabled": false,
                "agents_paused": false,
                "agents_paused_by": null,
                "agents_paused_by_name": null,
                "agents_paused_at": null,
                "segmentation_enabled": false,
                "require_full_classification": false,
                "transfer_match_window_days": 3,
                "ledger_start_date": null,
                "ar_account_id": null,
                "tax_payable_account_id": null,
                "sales_discounts_account_id": null,
                "default_revenue_account_id": null,
                "default_gain_loss_account_id": null,
                "ap_account_id": null,
                "payment_clearing_account_id": null,
                "auto_send_on_post": false,
                "processing_fee_account_id": null,
                "stripe_connect_account_id": null,
                "stripe_connect_onboarded_at": null,
                "online_payments_enabled": false,
                "accepted_payment_methods": ["card"],
                "payvy_inbound_address": null,
                "receipt_coverage_exclusion_patterns": null,
                "recurring_auto_post_enabled": true,
                "autopilot_enabled": false,
                "enabled_optional_checks": [],
            })
        );
    }

    // Read command must not lazily insert a row or emit events.
    let mut tx = app.store.begin(c).await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM company_settings")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);
    tx.rollback().await.unwrap();

    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert_eq!(evs["events"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn settings_update_applies_changes_emits_diff_event_and_refuses_no_change() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Enable segmentation (ported from Rails settings_spec.rb).
    let res = TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    assert_eq!(res["settings"]["segmentation_enabled"], true);
    assert_eq!(res["event_ids"].as_array().unwrap().len(), 1);

    // Disable segmentation.
    let res = TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": false }))
            .await,
    );
    assert_eq!(res["settings"]["segmentation_enabled"], false);

    // Enable grounded narratives independently of categorization (ported from Rails settings_spec.rb).
    let res = TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({
                "ai_enabled": true,
                "ai_narratives_enabled": true,
                "default_basis": "cash",
                "books_kept_elsewhere": true,
                "require_full_classification": true,
                // Already false: should NOT appear in the event diff.
                "ai_categorization_enabled": false,
            }),
        )
        .await,
    );
    assert_eq!(res["settings"]["ai_enabled"], true);
    assert_eq!(res["settings"]["ai_narratives_enabled"], true);
    assert_eq!(res["settings"]["ai_categorization_enabled"], false);
    assert_eq!(res["settings"]["default_basis"], "cash");
    assert_eq!(res["settings"]["books_kept_elsewhere"], true);
    assert_eq!(res["settings"]["require_full_classification"], true);

    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let latest = &evs["events"][0];
    assert_eq!(latest["kind"], "settings.updated");
    let changes = latest["payload"]["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 5);
    assert_eq!(changes["default_basis"], json!({ "from": "accrual", "to": "cash" }));
    assert_eq!(changes["ai_enabled"], json!({ "from": false, "to": true }));
    assert_eq!(changes["ai_narratives_enabled"], json!({ "from": false, "to": true }));
    assert_eq!(changes["books_kept_elsewhere"], json!({ "from": false, "to": true }));
    assert_eq!(
        changes["require_full_classification"],
        json!({ "from": false, "to": true })
    );
    assert!(!changes.contains_key("ai_categorization_enabled"));

    // No-op updates (empty or unchanged values) are refused as no_change.
    assert_eq!(code(app.run(&owner, c, "settings.update", empty()).await), "no_change");
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "default_basis": "cash" }))
                .await
        ),
        "no_change"
    );

    // Preview shows the new state without committing.
    let preview = TestApp::ok(
        app.preview(&owner, c, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["settings"]["default_basis"], "accrual");
    let after_preview = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(after_preview["settings"]["default_basis"], "cash");

    // Updating transfer_match_window_days persists and rejects out-of-range values.
    let updated_win = TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "transfer_match_window_days": 7 }))
            .await,
    );
    assert_eq!(updated_win["settings"]["transfer_match_window_days"], 7);
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "settings.update",
                json!({ "transfer_match_window_days": -1 })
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
                "settings.update",
                json!({ "transfer_match_window_days": 400 })
            )
            .await
        ),
        "invalid_input"
    );

    // Unknown or non-editable fields (e.g. agents_paused, ledger_start_date, Stripe) are rejected.
    for bad in [
        json!({ "agents_paused": true }),
        json!({ "ledger_start_date": "2026-01-01" }),
        json!({ "default_basis": "modified_cash" }),
        json!({ "stripe_connect_account_id": "acct_123" }),
    ] {
        assert_eq!(code(app.run(&owner, c, "settings.update", bad).await), "invalid_input");
    }
}

#[tokio::test]
async fn settings_update_requires_admin_and_person_only() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c = app.company(&owner).await;
    app.grant(c, &admin, Role::Admin).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    assert_eq!(
        code(
            app.run(&stranger, c, "settings.update", json!({ "ai_enabled": true }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "settings.update", json!({ "ai_enabled": true }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&accountant, c, "settings.update", json!({ "ai_enabled": true }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&agent, c, "settings.update", json!({ "ai_enabled": true }))
                .await
        ),
        "person_only"
    );

    let updated = TestApp::ok(
        app.run(&admin, c, "settings.update", json!({ "ai_enabled": true }))
            .await,
    );
    assert_eq!(updated["settings"]["ai_enabled"], true);
}

#[tokio::test]
async fn agents_pause_and_resume_records_audit_events_and_blocks_agent_writes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let admin = app.person("Bob Admin").await;
    let accountant = app.person("Carol Accountant").await;
    let viewer = app.person("Dave Viewer").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &admin, Role::Admin).await;
    app.grant(company_a, &accountant, Role::Accountant).await;
    app.grant(company_a, &viewer, Role::Viewer).await;

    let (agent_a, _) = app
        .agent(
            company_a,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (agent_b, _) = app
        .agent(
            company_b,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // Permission checks on pause/resume.
    assert_eq!(
        code(app.run(&viewer, company_a, "agents.pause", empty()).await),
        "forbidden"
    );
    // Resuming needs an admin even though any accountant may pause.
    assert_eq!(
        code(app.run(&accountant, company_a, "agents.resume", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent_a, company_a, "agents.pause", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent_a, company_a, "agents.resume", empty()).await),
        "person_only"
    );

    // Resuming when not paused is a no-op.
    assert_eq!(
        code(app.run(&owner, company_a, "agents.resume", empty()).await),
        "no_change"
    );

    // Before pausing, an agent write command passes the dispatcher gate (reaches execute).
    let before_pause = commands::run_spec(
        &app.state,
        &agent_a,
        company_a,
        &TEST_AGENT_WRITE_SPEC,
        empty(),
        Mode::Commit { confirm_token: None },
        |_cx, _input| Box::pin(async { Err(CommandError::Unknown("test.agent_write".into())) }),
    )
    .await;
    assert_eq!(code(before_pause), "unknown_command");

    // Pause agents on company A.
    let pause_time = Utc.with_ymd_and_hms(2026, 2, 1, 9, 30, 0).unwrap();
    app.set_now(pause_time);
    let paused = TestApp::ok(app.run(&admin, company_a, "agents.pause", empty()).await);
    assert_eq!(paused["settings"]["agents_paused"], true);
    assert_eq!(paused["settings"]["agents_paused_by_name"], "Bob Admin");
    assert_eq!(
        paused["settings"]["agents_paused_at"],
        serde_json::to_value(pause_time).unwrap()
    );

    // Pausing again is a no-op.
    assert_eq!(
        code(app.run(&admin, company_a, "agents.pause", empty()).await),
        "no_change"
    );
    // An accountant passes the permission gate for pausing (already paused, so no change).
    assert_eq!(
        code(app.run(&accountant, company_a, "agents.pause", empty()).await),
        "no_change"
    );

    // Agent write commands on company A are refused with `agents_paused` (both commit and preview).
    let err = commands::run_spec(
        &app.state,
        &agent_a,
        company_a,
        &TEST_AGENT_WRITE_SPEC,
        empty(),
        Mode::Commit { confirm_token: None },
        |_cx, _input| Box::pin(async { Err(CommandError::Unknown("test.agent_write".into())) }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "agents_paused");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let preview_err = commands::run_spec(
        &app.state,
        &agent_a,
        company_a,
        &TEST_AGENT_WRITE_SPEC,
        empty(),
        Mode::Preview,
        |_cx, _input| Box::pin(async { Err(CommandError::Unknown("test.agent_write".into())) }),
    )
    .await
    .unwrap_err();
    assert_eq!(preview_err.code(), "agents_paused");

    // Agent Read commands on company A are also refused with `agents_paused` while paused.
    for cmd in ["settings.get", "capabilities.get", "company.get", "inbox_address.get"] {
        assert_eq!(code(app.run(&agent_a, company_a, cmd, empty()).await), "agents_paused");
    }

    // Person write commands on company A still succeed while agents are paused.
    TestApp::ok(
        app.run(&owner, company_a, "settings.update", json!({ "ai_enabled": true }))
            .await,
    );

    // Agents on company B are unaffected by company A's pause.
    let other_company = commands::run_spec(
        &app.state,
        &agent_b,
        company_b,
        &TEST_AGENT_WRITE_SPEC,
        empty(),
        Mode::Commit { confirm_token: None },
        |_cx, _input| Box::pin(async { Err(CommandError::Unknown("test.agent_write".into())) }),
    )
    .await;
    assert_eq!(code(other_company), "unknown_command");

    // Resume agents on company A.
    let resumed = TestApp::ok(app.run(&owner, company_a, "agents.resume", empty()).await);
    assert_eq!(resumed["settings"]["agents_paused"], false);
    assert_eq!(resumed["settings"]["agents_paused_by"], Value::Null);
    assert_eq!(resumed["settings"]["agents_paused_by_name"], Value::Null);
    assert_eq!(resumed["settings"]["agents_paused_at"], Value::Null);

    // Agent Read and write commands on company A succeed again after resume.
    for cmd in ["settings.get", "capabilities.get", "company.get", "inbox_address.get"] {
        TestApp::ok(app.run(&agent_a, company_a, cmd, empty()).await);
    }
    let after_resume = commands::run_spec(
        &app.state,
        &agent_a,
        company_a,
        &TEST_AGENT_WRITE_SPEC,
        empty(),
        Mode::Commit { confirm_token: None },
        |_cx, _input| Box::pin(async { Err(CommandError::Unknown("test.agent_write".into())) }),
    )
    .await;
    assert_eq!(code(after_resume), "unknown_command");

    // Verify audit events `agent.all_paused` and `agent.all_resumed`.
    let evs = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await);
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"agent.all_paused"), "{kinds:?}");
    assert!(kinds.contains(&"agent.all_resumed"), "{kinds:?}");
}

#[tokio::test]
async fn capabilities_get_returns_current_protocol_flags() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read]).await;

    for actor in [&owner, &viewer, &agent] {
        let res = TestApp::ok(app.run(actor, c, "capabilities.get", empty()).await);
        assert_eq!(
            res["capabilities"],
            json!({
                "linked_adjustment_drafts": true,
                "conditional_journal_edits": true,
            })
        );
    }

    assert_eq!(
        code(app.run(&owner, c, "capabilities.get", json!({ "extra": 1 })).await),
        "invalid_input"
    );
}

#[tokio::test]
async fn inbox_address_create_get_rotate_and_lookup() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Initially no inbox address.
    let initial = TestApp::ok(app.run(&viewer, c, "inbox_address.get", empty()).await);
    assert_eq!(initial["has_inbox_address"], false);
    assert_eq!(initial["inbox_domain"], DEFAULT_INBOX_DOMAIN);
    assert_eq!(initial["created_at"], Value::Null);
    assert!(initial.get("inbox_token").is_none());
    assert_eq!(initial["inbox_email"], Value::Null);

    // Rotating before creating returns not_found (ported from Rails inbox_tokens_controller).
    assert_eq!(
        code(app.run(&owner, c, "inbox_address.rotate", empty()).await),
        "not_found"
    );

    // Permissions: Viewer -> forbidden, Agent -> person_only, Accountant -> allowed.
    assert_eq!(
        code(app.run(&viewer, c, "inbox_address.create", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent, c, "inbox_address.create", empty()).await),
        "person_only"
    );

    // Preview does not persist a token.
    let preview = TestApp::ok(app.preview(&accountant, c, "inbox_address.create", empty()).await);
    assert_eq!(preview["preview"], true);
    let preview_email = preview["inbox_email"].as_str().unwrap();
    let preview_token = parse_inbox_token(preview_email, Some(DEFAULT_INBOX_DOMAIN)).unwrap();
    let mut tx = app.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut tx, preview_token)
            .await
            .unwrap(),
        None
    );
    tx.rollback().await.unwrap();

    // Create inbox address (Accountant / editor role succeeds).
    let created = TestApp::ok(app.run(&accountant, c, "inbox_address.create", empty()).await);
    assert_eq!(created["has_inbox_address"], true);
    assert!(created.get("inbox_token").is_none());
    let first_email = created["inbox_email"].as_str().unwrap().to_owned();
    assert!(first_email.starts_with("receipts+"), "{first_email}");
    assert!(
        first_email.ends_with(&format!("@{DEFAULT_INBOX_DOMAIN}")),
        "{first_email}"
    );
    let first_token = parse_inbox_token(&first_email, Some(DEFAULT_INBOX_DOMAIN))
        .expect("parse created address")
        .to_owned();
    assert_eq!(first_token.len(), 48);

    // Stored value is a 32-byte SHA-256 hash, never the raw token.
    let mut scoped = app.store.begin(c).await.unwrap();
    let raw_hash: Vec<u8> = sqlx::query("SELECT token_hash FROM inbox_tokens WHERE revoked_at IS NULL")
        .fetch_one(&mut *scoped)
        .await
        .unwrap()
        .get("token_hash");
    assert_eq!(raw_hash.len(), 32);
    assert_ne!(raw_hash, first_token.as_bytes());
    assert_eq!(raw_hash, store_settings::hash_inbox_token(&first_token));
    scoped.rollback().await.unwrap();

    // Unscoped lookup resolves the raw token to company c, and clears the RLS GUC afterwards.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &first_token)
            .await
            .unwrap(),
        Some(c)
    );
    let visible_after_lookup: i64 = sqlx::query("SELECT count(*) AS n FROM inbox_tokens")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(visible_after_lookup, 0);
    unscoped.rollback().await.unwrap();

    // `inbox_address.get` shows the same address again (people copy it from settings),
    // never the bare token field.
    let got = TestApp::ok(app.run(&agent, c, "inbox_address.get", empty()).await);
    assert_eq!(got["has_inbox_address"], true);
    assert!(got.get("inbox_token").is_none());
    assert_eq!(got["inbox_email"], created["inbox_email"]);

    // Calling create a second time refuses with `inbox_address_exists`.
    assert_eq!(
        code(app.run(&owner, c, "inbox_address.create", empty()).await),
        "inbox_address_exists"
    );

    // Permissions on rotate: Viewer -> forbidden, Agent -> person_only.
    assert_eq!(
        code(app.run(&viewer, c, "inbox_address.rotate", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent, c, "inbox_address.rotate", empty()).await),
        "person_only"
    );

    // Rotate with a custom configured inbox domain.
    app.state.inbox_domain = "receipts.example.test".to_owned();
    let rotated = TestApp::ok(app.run(&owner, c, "inbox_address.rotate", empty()).await);
    assert_eq!(rotated["has_inbox_address"], true);
    assert_eq!(rotated["inbox_domain"], "receipts.example.test");
    assert!(rotated.get("inbox_token").is_none());
    let second_email = rotated["inbox_email"].as_str().unwrap().to_owned();
    assert_ne!(second_email, first_email);
    let second_token = parse_inbox_token(&second_email, Some("receipts.example.test"))
        .expect("parse rotated address")
        .to_owned();

    // Old token immediately stops resolving; new token resolves to company c.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &first_token)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &second_token)
            .await
            .unwrap(),
        Some(c)
    );
    unscoped.rollback().await.unwrap();

    // Neither raw token nor full email appears in the event log.
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let serialized_events = evs.to_string();
    assert!(!serialized_events.contains(&first_token));
    assert!(!serialized_events.contains(&second_token));
    assert!(!serialized_events.contains(&first_email));
    assert!(!serialized_events.contains(&second_email));
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["inbox_address.rotated", "inbox_address.created"]);
}

#[tokio::test]
async fn rls_isolates_settings_and_inbox_tokens_across_companies() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let a = app.company(&alice).await;
    let b = app.company(&alice).await;

    TestApp::ok(
        app.run(
            &alice,
            a,
            "settings.update",
            json!({ "default_basis": "cash", "books_kept_elsewhere": true }),
        )
        .await,
    );
    let b_settings = TestApp::ok(app.run(&alice, b, "settings.get", empty()).await);
    assert_eq!(b_settings["settings"]["default_basis"], "accrual");
    assert_eq!(b_settings["settings"]["books_kept_elsewhere"], false);

    let a_created = TestApp::ok(app.run(&alice, a, "inbox_address.create", empty()).await);
    let b_created = TestApp::ok(app.run(&alice, b, "inbox_address.create", empty()).await);
    let a_token = parse_inbox_token(a_created["inbox_email"].as_str().unwrap(), None).unwrap();
    let b_token = parse_inbox_token(b_created["inbox_email"].as_str().unwrap(), None).unwrap();

    // Unscoped sees zero rows in both tables.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let settings_n: i64 = sqlx::query("SELECT count(*) AS n FROM company_settings")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    let tokens_n: i64 = sqlx::query("SELECT count(*) AS n FROM inbox_tokens")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(settings_n, 0);
    assert_eq!(tokens_n, 0);

    // Lookup resolves each token to its own company.
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, a_token)
            .await
            .unwrap(),
        Some(a)
    );
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, b_token)
            .await
            .unwrap(),
        Some(b)
    );
    unscoped.rollback().await.unwrap();

    // Global uniqueness of token_hash prevents two companies from storing the same hash.
    let c = app.company(&alice).await;
    let mut tx_c = app.store.begin(c).await.unwrap();
    let err = store_settings::create_inbox_token(&mut tx_c, c, a_token, None, app.now())
        .await
        .unwrap_err();
    assert!(matches!(err, store_settings::InboxTokenError::DuplicateHash), "{err:?}");
    tx_c.rollback().await.unwrap();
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
async fn mcp_exposes_read_settings_commands_and_hides_person_only_writes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (_, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    let list = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();

    for expected in ["settings_get", "capabilities_get", "inbox_address_get"] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    for hidden in [
        "settings_update",
        "agents_pause",
        "agents_resume",
        "inbox_address_create",
        "inbox_address_rotate",
    ] {
        assert!(!names.contains(&hidden), "person-only {hidden} must not appear in MCP");
    }

    let cap = mcp(
        &app,
        &key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "capabilities_get", "arguments": {} } }),
    )
    .await;
    assert_eq!(
        cap["result"]["structuredContent"]["capabilities"],
        json!({
            "linked_adjustment_drafts": true,
            "conditional_journal_edits": true,
        })
    );
}

#[tokio::test]
async fn settings_update_validates_processing_fee_account_id() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let expense = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({ "number": "6150", "name": "Merchant Fees", "account_type": "expense" }),
        )
        .await,
    );
    let expense_id = expense["account"]["id"].as_str().unwrap().to_owned();

    let asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({ "number": "1010", "name": "Checking", "account_type": "asset" }),
        )
        .await,
    );
    let asset_id = asset["account"]["id"].as_str().unwrap().to_owned();

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "settings.update",
                json!({ "processing_fee_account_id": asset_id }),
            )
            .await
        ),
        "invalid_processing_fee_account"
    );

    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "processing_fee_account_id": expense_id }),
        )
        .await,
    );
    assert_eq!(updated["settings"]["processing_fee_account_id"], expense_id);

    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "processing_fee_account_id": null }),
        )
        .await,
    );
    assert_eq!(cleared["settings"]["processing_fee_account_id"], Value::Null);
}

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::proposal::TITLE_MAX;
use visibooks_server::Actor;
use visibooks_store::mutation_decisions;

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected Actor::Person"),
    }
}

fn agent_key_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Agent { key_id, .. } => *key_id,
        _ => panic!("expected Actor::Agent"),
    }
}

async fn create_account(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    number: &str,
    name: &str,
    acct_type: &str,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "number": number,
                "name": name,
                "account_type": acct_type,
            }),
        )
        .await,
    );
    res["account"]["id"].as_str().unwrap().parse().unwrap()
}

fn sample_journal_payload(debit_acct: Uuid, credit_acct: Uuid, date: &str, memo: &str, amount: i64) -> Value {
    json!({
        "entry_date": date,
        "memo": memo,
        "entry_type": "standard",
        "lines": [
            { "account_id": debit_acct, "side": "debit", "amount": amount },
            { "account_id": credit_acct, "side": "credit", "amount": amount },
        ]
    })
}

async fn setup_books(app: &TestApp) -> (Actor, Uuid, Actor, String, Uuid, Uuid) {
    let owner = app.person("Alice Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;
    let bank = create_account(app, &owner, company, "1010", "Checking", "asset").await;
    let expense = create_account(app, &owner, company, "5010", "Supplies", "expense").await;
    let (agent, raw_key) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    (owner, company, agent, raw_key, bank, expense)
}

#[tokio::test]
async fn proposal_create_queues_without_posting_and_stores_preview() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let key_id = agent_key_id(&agent);

    let payload = sample_journal_payload(expense, bank, "2026-02-15", "Accrue February insurance", 12_000);
    let create_input = json!({
        "kind": "journal_entry",
        "rationale": "Monthly insurance accrual per policy schedule, matching prior months.",
        "payload": payload,
    });

    // Previewing proposal.create itself must not persist any proposal, period, or event.
    let dry = TestApp::ok(
        app.preview(&agent, company, "proposal.create", create_input.clone())
            .await,
    );
    assert_eq!(dry["preview"], true);
    assert_eq!(dry["proposal"]["status"], "pending");
    let listed_after_dry = TestApp::ok(app.run(&owner, company, "proposal.list", empty()).await);
    assert!(listed_after_dry["proposals"].as_array().unwrap().is_empty());

    // Commit proposal.create.
    let res = TestApp::ok(app.run(&agent, company, "proposal.create", create_input).await);
    let p = &res["proposal"];
    let proposal_id: Uuid = p["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(p["kind"], "journal_entry");
    assert_eq!(p["status"], "pending");
    assert!(p["title"].is_null());
    assert_eq!(p["proposed_by"], key_id.to_string());
    assert_eq!(p["proposed_by_name"], "test agent");
    assert!(p["reviewed_by"].is_null());
    assert!(p["reviewed_at"].is_null());
    assert!(p["executed_at"].is_null());
    assert!(res["message"].as_str().unwrap().contains("approved"));

    // Stored preview comes from running journal.create in preview mode.
    let preview_lines = p["preview"]["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(preview_lines.len(), 2);
    assert_eq!(preview_lines[0]["account_number"], "5010");
    assert_eq!(preview_lines[0]["account_name"], "Supplies");
    assert_eq!(preview_lines[0]["side"], "debit");
    assert_eq!(preview_lines[0]["amount"], 12_000);
    assert_eq!(p["preview"]["journal_entry"]["total_debits"], 12_000);
    assert_eq!(p["preview"]["journal_entry"]["total_credits"], 12_000);

    // Nothing posted and no February period leaked out of the preview savepoint.
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert!(entries["journal_entries"].as_array().unwrap().is_empty());
    let periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    let period_names: Vec<&str> = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pr| pr["name"].as_str().unwrap())
        .collect();
    assert!(
        !period_names.iter().any(|n| n.contains("February")),
        "preview must roll back auto-created period, got {period_names:?}"
    );

    // Event proposal.created recorded and linked to the agent's mutation decision.
    let decision_id = res["mutation_decision_id"].as_str().unwrap();
    let events = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "proposal.created", "entity_id": proposal_id }),
        )
        .await,
    );
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["mutation_decision_id"], decision_id);
    assert_eq!(evs[0]["payload"]["payload_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(evs[0]["payload"]["proposal_id"], proposal_id.to_string());
}

#[tokio::test]
async fn proposal_title_squishing_trimming_and_omission() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let payload = sample_journal_payload(expense, bank, "2026-01-20", "Stripe fee", 500);

    // Squishes whitespace and trims outer spaces.
    let r1 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "title": "  Record missing Stripe   application fee ",
                "rationale": "Monthly Stripe application fee missing from ledger.",
                "payload": payload,
            }),
        )
        .await,
    );
    assert_eq!(r1["proposal"]["title"], "Record missing Stripe application fee");

    let list = TestApp::ok(
        app.run(&owner, company, "proposal.list", json!({ "status": "pending" }))
            .await,
    );
    assert_eq!(list["proposals"][0]["title"], "Record missing Stripe application fee");

    // Over-long title is trimmed to 120 chars rather than rejected.
    let overlong = "x".repeat(300);
    let r2 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "title": overlong,
                "rationale": "Testing overlong title trimming behavior.",
                "payload": payload,
            }),
        )
        .await,
    );
    assert_eq!(r2["proposal"]["title"].as_str().unwrap().chars().count(), TITLE_MAX);

    // Omitted or blank title stores null.
    let r3 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "title": "   ",
                "rationale": "Testing blank title normalizes to null.",
                "payload": payload,
            }),
        )
        .await,
    );
    assert!(r3["proposal"]["title"].is_null());
}

#[tokio::test]
async fn proposal_create_refuses_unbalanced_missing_rationale_and_bad_targets() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let valid_payload = sample_journal_payload(expense, bank, "2026-01-20", "Valid memo", 10_000);

    // Unbalanced lines refused.
    let unbalanced = json!({
        "entry_date": "2026-01-20",
        "memo": "Unbalanced",
        "lines": [
            { "account_id": expense, "side": "debit", "amount": 100 },
            { "account_id": bank, "side": "credit", "amount": 50 },
        ]
    });
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "Attempting to propose an unbalanced entry.",
                    "payload": unbalanced,
                })
            )
            .await
        ),
        "unbalanced"
    );

    // Single line refused.
    let one_line = json!({
        "entry_date": "2026-01-20",
        "lines": [
            { "account_id": expense, "side": "debit", "amount": 100 },
        ]
    });
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "Attempting to propose a single-line entry.",
                    "payload": one_line,
                })
            )
            .await
        ),
        "single_line"
    );

    // Empty / too-short rationale refused.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "",
                    "payload": valid_payload,
                })
            )
            .await
        ),
        "invalid_rationale"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "too short",
                    "payload": valid_payload,
                })
            )
            .await
        ),
        "invalid_rationale"
    );

    // Cross-company account refused before creating a proposal.
    let other_company = app.company(&owner).await;
    let foreign_acct = create_account(&app, &owner, other_company, "5099", "Foreign Expense", "expense").await;
    let foreign_payload = sample_journal_payload(foreign_acct, bank, "2026-01-20", "Cross-book", 500);
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "Attempting to reference an account from another company.",
                    "payload": foreign_payload,
                })
            )
            .await
        ),
        "account_not_found"
    );

    // Unsupported kind refused as invalid_input.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "automation",
                    "rationale": "Automations belong to a later phase, not 37.",
                    "payload": valid_payload,
                })
            )
            .await
        ),
        "invalid_input"
    );

    // None of those failures created a proposal.
    let list = TestApp::ok(app.run(&owner, company, "proposal.list", empty()).await);
    assert!(list["proposals"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn proposal_approve_executes_stored_payload_posts_entry_and_records_decision() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let owner_id = person_id(&owner);

    // Approval never auto-creates a period; open February 2026 explicitly.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );

    let payload = sample_journal_payload(expense, bank, "2026-02-15", "Accrue February insurance", 12_000);
    let created = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "title": "Accrue February insurance",
                "rationale": "Monthly insurance accrual per policy schedule, matching prior months.",
                "payload": payload,
            }),
        )
        .await,
    );
    let proposal_id: Uuid = created["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Advance clock before approval so reviewed_at / executed_at differ from created_at.
    let approve_time = Utc.with_ymd_and_hms(2026, 2, 16, 9, 30, 0).unwrap();
    app.set_now(approve_time);

    let approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    let p = &approved["proposal"];
    assert_eq!(p["status"], "approved");
    assert_eq!(p["reviewed_by"], owner_id.to_string());
    assert_eq!(p["reviewed_by_name"], "Alice Owner");
    assert_eq!(p["reviewed_at"], json!(approve_time));
    assert_eq!(p["executed_at"], json!(approve_time));

    let je_id: Uuid = p["result"]["journal_entry_id"].as_str().unwrap().parse().unwrap();
    let payload_sha = p["result"]["payload_sha256"].as_str().unwrap();
    assert_eq!(payload_sha.len(), 64);
    let decision_id: Uuid = p["result"]["mutation_decision_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(p["result"]["mutation_policy"]["policy_id"], "AGENT_APPROVAL_V1");
    assert_eq!(p["result"]["mutation_policy"]["outcome"], "auto_execute");
    assert_eq!(p["result"]["mutation_policy"]["reason"], "human_approval");

    // Journal entry was created and posted with exact stored payload.
    let je = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": je_id })).await);
    assert_eq!(je["journal_entry"]["status"], "posted");
    assert_eq!(je["journal_entry"]["memo"], "Accrue February insurance");
    assert_eq!(je["journal_entry"]["entry_date"], "2026-02-15");
    assert_eq!(je["journal_entry"]["total_debits"], 12_000);
    assert_eq!(je["journal_entry"]["total_credits"], 12_000);
    assert_eq!(je["journal_entry"]["created_by"], owner_id.to_string());

    // MutationDecision row recorded with payload_sha256 evidence.
    let mut tx = app.store.begin(company).await.unwrap();
    let dec = mutation_decisions::get(&mut tx, decision_id)
        .await
        .unwrap()
        .expect("approval decision recorded");
    tx.rollback().await.unwrap();
    assert_eq!(dec.policy_name, "AGENT_APPROVAL");
    assert_eq!(dec.policy_version, 1);
    assert_eq!(dec.outcome, "auto_execute");
    assert_eq!(dec.reason, "human_approval");
    assert_eq!(dec.source, "proposal.approve");
    assert_eq!(dec.initiator_kind, "person");
    assert_eq!(dec.initiator_id, Some(owner_id));
    assert_eq!(dec.subject_id, Some(proposal_id));
    assert_eq!(dec.evidence["payload_sha256"], payload_sha);
    assert_eq!(dec.evidence["verb"], "journal_entry");

    // proposal.approved event emitted with payload_sha256 and linked to decision_id.
    let evs = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "proposal.approved", "entity_id": proposal_id }),
        )
        .await,
    );
    let ev_arr = evs["events"].as_array().unwrap();
    assert_eq!(ev_arr.len(), 1);
    assert_eq!(ev_arr[0]["mutation_decision_id"], decision_id.to_string());
    assert_eq!(ev_arr[0]["payload"]["payload_sha256"], payload_sha);
    assert_eq!(ev_arr[0]["payload"]["journal_entry_id"], je_id.to_string());

    // Re-approving or rejecting a decided proposal is refused.
    assert_eq!(
        code(
            app.run(&owner, company, "proposal.approve", json!({ "id": proposal_id }))
                .await
        ),
        "proposal_not_pending"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "proposal.reject",
                json!({ "id": proposal_id, "reason": "too late" })
            )
            .await
        ),
        "proposal_not_pending"
    );
}

#[tokio::test]
async fn proposal_approve_revalidates_stale_state_and_rolls_back_atomically() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;

    // --- Case 1: period closed after proposal creation ---
    let feb = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );
    let feb_id: Uuid = feb["period"]["id"].as_str().unwrap().parse().unwrap();

    let p1 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Accrue February supplies before close.",
                "payload": sample_journal_payload(expense, bank, "2026-02-15", "Feb supplies", 4200),
            }),
        )
        .await,
    );
    let p1_id: Uuid = p1["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Now close February before approval.
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": feb_id })).await);

    let failed1 = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": p1_id }))
            .await,
    );
    assert_eq!(failed1["proposal"]["status"], "failed");
    assert!(failed1["proposal"]["executed_at"].is_null());
    assert_eq!(failed1["proposal"]["result"]["error"]["code"], "period_not_open");
    assert_eq!(
        failed1["proposal"]["result"]["payload_sha256"].as_str().unwrap().len(),
        64
    );
    assert!(failed1["proposal"]["result"]["mutation_decision_id"].is_string());

    // Zero journal entries created.
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert!(entries["journal_entries"].as_array().unwrap().is_empty());

    // proposal.failed event recorded.
    let evs = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "proposal.failed", "entity_id": p1_id }),
        )
        .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
    assert_eq!(evs["events"][0]["payload"]["error_code"], "period_not_open");

    // --- Case 2: account deactivated after proposal creation ---
    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
        )
        .await,
    );
    let p2 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "March supplies purchase on checking account.",
                "payload": sample_journal_payload(expense, bank, "2026-03-10", "Mar supplies", 1800),
            }),
        )
        .await,
    );
    let p2_id: Uuid = p2["proposal"]["id"].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run(&owner, company, "account.deactivate", json!({ "id": expense }))
            .await,
    );

    let failed2 = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": p2_id }))
            .await,
    );
    assert_eq!(failed2["proposal"]["status"], "failed");
    assert_eq!(failed2["proposal"]["result"]["error"]["code"], "account_inactive");
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert!(entries["journal_entries"].as_array().unwrap().is_empty());

    // --- Case 3: mid-execution failure during journal.post rolls back journal.create ---
    // Company with books NOT opened yet (ledger_start_date = NULL) but an open
    // April 2026 period: journal.create succeeds inside the savepoint (creating
    // a draft), then journal.post fails with ledger_start_date_missing ->
    // savepoint must roll back the draft and journal.created event cleanly.
    let unopened = app.company(&owner).await;
    TestApp::ok(
        app.run(
            &owner,
            unopened,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let u_bank = create_account(&app, &owner, unopened, "1010", "Checking", "asset").await;
    let u_exp = create_account(&app, &owner, unopened, "5010", "Supplies", "expense").await;
    let (u_agent, _) = app
        .agent(unopened, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    let p3 = TestApp::ok(
        app.run(
            &u_agent,
            unopened,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Proposing before opening balances are saved to test savepoint rollback.",
                "payload": sample_journal_payload(u_exp, u_bank, "2026-04-15", "Unopened test", 2500),
            }),
        )
        .await,
    );
    let p3_id: Uuid = p3["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let failed3 = TestApp::ok(
        app.run(&owner, unopened, "proposal.approve", json!({ "id": p3_id }))
            .await,
    );
    assert_eq!(failed3["proposal"]["status"], "failed");
    assert_eq!(
        failed3["proposal"]["result"]["error"]["code"],
        "ledger_start_date_missing"
    );

    // Nothing partial survived: zero journal entries, zero journal.created events.
    let u_entries = TestApp::ok(app.run(&owner, unopened, "journal.list", empty()).await);
    assert!(u_entries["journal_entries"].as_array().unwrap().is_empty());
    let u_je_events = TestApp::ok(
        app.run(&owner, unopened, "event.list", json!({ "kind": "journal.created" }))
            .await,
    );
    assert!(u_je_events["events"].as_array().unwrap().is_empty());
    assert_eq!(failed3["event_ids"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn proposal_reject_records_reviewer_and_posts_nothing() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let owner_id = person_id(&owner);

    let payload = sample_journal_payload(expense, bank, "2026-02-15", "Wrong account", 5_000);
    let p1 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Proposed supplies entry that reviewer will reject.",
                "payload": payload,
            }),
        )
        .await,
    );
    let p1_id: Uuid = p1["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let reject_time = Utc.with_ymd_and_hms(2026, 2, 16, 14, 0, 0).unwrap();
    app.set_now(reject_time);

    let rejected = TestApp::ok(
        app.run(
            &owner,
            company,
            "proposal.reject",
            json!({ "id": p1_id, "reason": "  wrong account  " }),
        )
        .await,
    );
    let p = &rejected["proposal"];
    assert_eq!(p["status"], "rejected");
    assert_eq!(p["reviewed_by"], owner_id.to_string());
    assert_eq!(p["reviewed_by_name"], "Alice Owner");
    assert_eq!(p["reviewed_at"], json!(reject_time));
    assert!(p["executed_at"].is_null());
    assert_eq!(p["result"]["reason"], "wrong account");

    // Nothing posted.
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert!(entries["journal_entries"].as_array().unwrap().is_empty());

    // Event proposal.rejected emitted.
    let evs = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "proposal.rejected", "entity_id": p1_id }),
        )
        .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
    assert_eq!(evs["events"][0]["payload"]["reason"], "wrong account");

    // Rejecting without reason stores empty result object.
    let p2 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Second proposal rejected without explicit reason.",
                "payload": payload,
            }),
        )
        .await,
    );
    let p2_id: Uuid = p2["proposal"]["id"].as_str().unwrap().parse().unwrap();
    let r2 = TestApp::ok(
        app.run(&owner, company, "proposal.reject", json!({ "id": p2_id }))
            .await,
    );
    assert_eq!(r2["proposal"]["status"], "rejected");
    assert_eq!(r2["proposal"]["result"], json!({}));

    // Re-rejecting or approving after rejection is refused.
    assert_eq!(
        code(
            app.run(&owner, company, "proposal.reject", json!({ "id": p1_id }))
                .await
        ),
        "proposal_not_pending"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "proposal.approve", json!({ "id": p1_id }))
                .await
        ),
        "proposal_not_pending"
    );
}

#[tokio::test]
async fn proposal_approve_and_reject_are_person_only_role_checked_and_rls_isolated() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let viewer = app.person("Victor Viewer").await;
    let accountant = app.person("Ada Accountant").await;
    app.grant(company, &viewer, Role::Viewer).await;
    app.grant(company, &accountant, Role::Accountant).await;

    // Even a full-scope agent key [Read, Prepare, Post] cannot approve or reject or post directly.
    let (full_agent, full_agent_key) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (read_agent, _) = app.agent(company, &owner, &[Permission::Read]).await;

    let payload = sample_journal_payload(expense, bank, "2026-01-22", "Role test", 3_000);

    // Read-only agent cannot create proposals.
    assert_eq!(
        code(
            app.run(
                &read_agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "Read-only agent attempting to propose a journal entry.",
                    "payload": payload,
                })
            )
            .await
        ),
        "mutation_not_authorized"
    );

    let created = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Proposing entry to verify approval access controls.",
                "payload": payload,
            }),
        )
        .await,
    );
    let proposal_id: Uuid = created["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Agent keys are refused on approve and reject with person_only.
    assert_eq!(
        code(
            app.run(&full_agent, company, "proposal.approve", json!({ "id": proposal_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&full_agent, company, "proposal.reject", json!({ "id": proposal_id }))
                .await
        ),
        "person_only"
    );

    // MCP hides person-only proposal.approve and proposal.reject while exposing create/list/get.
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {full_agent_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let mcp_body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let tool_names: Vec<&str> = mcp_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"propose_journal_entry"));
    assert!(tool_names.contains(&"propose_reversal"));
    assert!(tool_names.contains(&"propose_closing_entry"));
    assert!(tool_names.contains(&"list_proposals"));
    assert!(tool_names.contains(&"proposal_get"));
    assert!(!tool_names.contains(&"proposal_approve"));
    assert!(!tool_names.contains(&"proposal_reject"));

    // Viewer can read, but cannot approve or reject.
    TestApp::ok(
        app.run(&viewer, company, "proposal.get", json!({ "id": proposal_id }))
            .await,
    );
    TestApp::ok(app.run(&viewer, company, "proposal.list", empty()).await);
    assert_eq!(
        code(
            app.run(&viewer, company, "proposal.approve", json!({ "id": proposal_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, company, "proposal.reject", json!({ "id": proposal_id }))
                .await
        ),
        "forbidden"
    );

    // Cross-company RLS isolation: another company's owner cannot see or act on this proposal.
    let stranger = app.person("Sam Stranger").await;
    let other_company = app.company(&stranger).await;
    assert_eq!(
        code(
            app.run(&stranger, other_company, "proposal.get", json!({ "id": proposal_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &stranger,
                other_company,
                "proposal.approve",
                json!({ "id": proposal_id })
            )
            .await
        ),
        "not_found"
    );
    let other_list = TestApp::ok(app.run(&stranger, other_company, "proposal.list", empty()).await);
    assert!(other_list["proposals"].as_array().unwrap().is_empty());

    // Accountant (role that may post) can approve.
    let approved = TestApp::ok(
        app.run(&accountant, company, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["reviewed_by_name"], "Ada Accountant");
}

#[tokio::test]
async fn proposal_list_filters_orders_caps_and_get_serves_any_status() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let payload = sample_journal_payload(expense, bank, "2026-01-20", "List test", 1_000);

    // Create 55 proposals at ascending timestamps.
    let mut ids = Vec::new();
    for i in 0..55u32 {
        app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 10, i / 60, i % 60).unwrap());
        let r = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "title": format!("Proposal #{i}"),
                    "rationale": format!("Automated test proposal number {i} for queue ordering."),
                    "payload": payload,
                }),
            )
            .await,
        );
        ids.push(r["proposal"]["id"].as_str().unwrap().parse::<Uuid>().unwrap());
    }

    // Approve the oldest, reject the second oldest.
    TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": ids[0] }))
            .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "proposal.reject",
            json!({ "id": ids[1], "reason": "no" }),
        )
        .await,
    );

    // Agent list caps at 50, newest first.
    let agent_list = TestApp::ok(app.run(&agent, company, "proposal.list", empty()).await);
    let agent_arr = agent_list["proposals"].as_array().unwrap();
    assert_eq!(agent_arr.len(), 50);
    assert_eq!(agent_arr[0]["id"], ids[54].to_string());
    assert_eq!(agent_arr[49]["id"], ids[5].to_string());

    // Person list defaults to 100 cap, so sees all 55.
    let owner_list = TestApp::ok(app.run(&owner, company, "proposal.list", empty()).await);
    assert_eq!(owner_list["proposals"].as_array().unwrap().len(), 55);

    // Explicit limit respected.
    let limited = TestApp::ok(app.run(&owner, company, "proposal.list", json!({ "limit": 3 })).await);
    assert_eq!(limited["proposals"].as_array().unwrap().len(), 3);

    // Status filter works for pending / approved / rejected / failed.
    let approved_list = TestApp::ok(
        app.run(&owner, company, "proposal.list", json!({ "status": "approved" }))
            .await,
    );
    assert_eq!(approved_list["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(approved_list["proposals"][0]["id"], ids[0].to_string());

    let rejected_list = TestApp::ok(
        app.run(&owner, company, "proposal.list", json!({ "status": "rejected" }))
            .await,
    );
    assert_eq!(rejected_list["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(rejected_list["proposals"][0]["id"], ids[1].to_string());

    // proposal.get serves any status (approved, rejected, pending).
    for (id, expected) in [(ids[0], "approved"), (ids[1], "rejected"), (ids[54], "pending")] {
        let got = TestApp::ok(app.run(&owner, company, "proposal.get", json!({ "id": id })).await);
        assert_eq!(got["proposal"]["status"], expected);
    }
}

#[tokio::test]
async fn concurrent_approve_only_executes_once() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let payload = sample_journal_payload(expense, bank, "2026-01-25", "Race test", 7_500);

    let created = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Testing concurrent approval row locking under FOR UPDATE.",
                "payload": payload,
            }),
        )
        .await,
    );
    let proposal_id: Uuid = created["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let (r1, r2) = tokio::join!(
        app.run(&owner, company, "proposal.approve", json!({ "id": proposal_id })),
        app.run(&owner, company, "proposal.approve", json!({ "id": proposal_id })),
    );

    let (ok_res, err_res) = match (r1, r2) {
        (Ok(v), Err(e)) => (v, e),
        (Err(e), Ok(v)) => (v, e),
        other => panic!("expected exactly one ok and one error, got {other:?}"),
    };
    assert_eq!(ok_res["proposal"]["status"], "approved");
    assert_eq!(err_res.code(), "proposal_not_pending");

    // Exactly one posted journal entry exists.
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert_eq!(entries["journal_entries"].as_array().unwrap().len(), 1);
}

// ── Issue #37: reversal, closing_entry, and no-period-on-approval tests ───────

#[allow(clippy::too_many_arguments)]
async fn post_simple_entry(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    debit_acct: Uuid,
    credit_acct: Uuid,
    date: &str,
    memo: &str,
    amount: i64,
) -> Uuid {
    let draft = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let id: Uuid = draft["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": id })).await);
    id
}

#[tokio::test]
async fn proposal_approve_never_creates_period_for_journal_or_closing_entry() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let revenue = create_account(&app, &owner, company, "4010", "Rent Income", "revenue").await;
    let capital = create_account(&app, &owner, company, "3240", "Partner Capital", "equity").await;

    // Post Jan 2026 revenue so there is P&L to close on Jan 31 (default entry_date = 2026-02-01).
    post_simple_entry(&app, &owner, company, bank, revenue, "2026-01-15", "Jan rent", 50_000).await;

    // Only January 2026 period exists; February 2026 does NOT exist.
    let before_periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    assert_eq!(before_periods["periods"].as_array().unwrap().len(), 1);

    // 1. Journal entry proposal for 2026-02-15: create succeeds (preview rolls back), approve refuses with period_not_found.
    let je_prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "February supplies entry before February period exists.",
                "payload": sample_journal_payload(expense, bank, "2026-02-15", "Feb supplies", 2_000),
            }),
        )
        .await,
    );
    let je_prop_id: Uuid = je_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let je_failed = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": je_prop_id }))
            .await,
    );
    assert_eq!(je_failed["proposal"]["status"], "failed");
    assert_eq!(je_failed["proposal"]["result"]["error"]["code"], "period_not_found");

    // 2. Closing entry proposal defaulting to 2026-02-01: create succeeds, approve refuses with period_not_found.
    let close_prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close January into partner capital before February period exists.",
                "payload": {
                    "close_date": "2026-01-31",
                    "splits": [{ "account_id": capital, "percent": "100" }],
                },
            }),
        )
        .await,
    );
    let close_prop_id: Uuid = close_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let close_failed = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": close_prop_id }))
            .await,
    );
    assert_eq!(close_failed["proposal"]["status"], "failed");
    assert_eq!(close_failed["proposal"]["result"]["error"]["code"], "period_not_found");

    // Still only January 2026 period and only the original Jan rent entry!
    let after_periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    assert_eq!(after_periods["periods"].as_array().unwrap().len(), 1);
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert_eq!(entries["journal_entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn reversal_proposal_queues_flipped_preview_and_approval_reverses_entry() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let owner_id = person_id(&owner);

    let orig_id = post_simple_entry(
        &app,
        &owner,
        company,
        expense,
        bank,
        "2026-01-15",
        "March vendor bill",
        4_200,
    )
    .await;

    let input = json!({
        "kind": "reversal",
        "title": "Reverse duplicate vendor bill",
        "rationale": "Duplicate of the March vendor bill posting.",
        "payload": { "journal_entry_id": orig_id },
    });

    // Dry-run previewing proposal.create does not persist proposal or reverse entry.
    let dry = TestApp::ok(app.preview(&agent, company, "proposal.create", input.clone()).await);
    assert_eq!(dry["preview"], true);
    assert_eq!(dry["proposal"]["kind"], "reversal");

    // Commit proposal.create.
    let created = TestApp::ok(app.run(&agent, company, "proposal.create", input).await);
    let p = &created["proposal"];
    let prop_id: Uuid = p["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(p["kind"], "reversal");
    assert_eq!(p["status"], "pending");
    assert_eq!(p["payload"]["journal_entry_id"], orig_id.to_string());

    // Preview shows the flipped lines and Reversal memo.
    let rev_preview = &p["preview"]["reversal"];
    assert_eq!(rev_preview["entry_type"], "reversing");
    assert_eq!(rev_preview["reversal_of_id"], orig_id.to_string());
    assert_eq!(rev_preview["memo"], "Reversal of: March vendor bill");
    assert_eq!(rev_preview["total_debits"], 4_200);
    assert_eq!(rev_preview["total_credits"], 4_200);
    let flipped_lines = rev_preview["lines"].as_array().unwrap();
    assert_eq!(flipped_lines.len(), 2);
    let exp_line = flipped_lines.iter().find(|l| l["account_number"] == "5010").unwrap();
    assert_eq!(exp_line["side"], "credit");
    assert_eq!(exp_line["amount"], 4_200);
    let bank_line = flipped_lines.iter().find(|l| l["account_number"] == "1010").unwrap();
    assert_eq!(bank_line["side"], "debit");
    assert_eq!(bank_line["amount"], 4_200);

    // Original entry is STILL posted (nothing reversed yet).
    let orig_before = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": orig_id })).await);
    assert_eq!(orig_before["journal_entry"]["status"], "posted");
    assert!(orig_before["journal_entry"]["reversed_by_id"].is_null());

    // Agent cannot approve.
    assert_eq!(
        code(
            app.run(&agent, company, "proposal.approve", json!({ "id": prop_id }))
                .await
        ),
        "person_only"
    );

    // Owner approves -> runs journal.reverse under the lock.
    let approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop_id }))
            .await,
    );
    let ap = &approved["proposal"];
    assert_eq!(ap["status"], "approved");
    assert_eq!(ap["result"]["reversed_entry_id"], orig_id.to_string());
    let rev_id: Uuid = ap["result"]["reversal_entry_id"].as_str().unwrap().parse().unwrap();

    // Original is marked reversed, reversal is posted and linked, created by owner.
    let orig_after = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": orig_id })).await);
    assert_eq!(orig_after["journal_entry"]["status"], "reversed");
    assert_eq!(orig_after["journal_entry"]["reversed_by_id"], rev_id.to_string());

    let rev_after = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": rev_id })).await);
    assert_eq!(rev_after["journal_entry"]["status"], "posted");
    assert_eq!(rev_after["journal_entry"]["entry_type"], "reversing");
    assert_eq!(rev_after["journal_entry"]["reversal_of_id"], orig_id.to_string());
    assert_eq!(rev_after["journal_entry"]["created_by"], owner_id.to_string());

    // Event proposal.approved carries both entry ids.
    let evs = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "proposal.approved", "entity_id": prop_id }),
        )
        .await,
    );
    assert_eq!(evs["events"][0]["payload"]["reversed_entry_id"], orig_id.to_string());
    assert_eq!(evs["events"][0]["payload"]["reversal_entry_id"], rev_id.to_string());
}

#[tokio::test]
async fn reversal_proposal_refuses_invalid_targets_and_revalidates_stale_state() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;

    // 1. Draft entry -> entry_not_posted.
    let draft = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            sample_journal_payload(expense, bank, "2026-01-12", "Draft", 1_000),
        )
        .await,
    );
    let draft_id: Uuid = draft["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "reversal",
                    "rationale": "Attempting to propose reversing a draft entry.",
                    "payload": { "journal_entry_id": draft_id },
                })
            )
            .await
        ),
        "entry_not_posted"
    );
    // Delete draft so we can close periods later in the test.
    TestApp::ok(
        app.run(&owner, company, "journal.delete", json!({ "id": draft_id }))
            .await,
    );

    // 2. Already reversed entry -> entry_already_reversed, and reversing entry -> cannot_reverse_reversal.
    let posted_id = post_simple_entry(&app, &owner, company, expense, bank, "2026-01-15", "Orig", 4_200).await;
    let rev_res = TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": posted_id }))
            .await,
    );
    let reversal_id: Uuid = rev_res["reversal"]["id"].as_str().unwrap().parse().unwrap();

    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "reversal",
                    "rationale": "Trying to reverse an already-reversed entry twice.",
                    "payload": { "journal_entry_id": posted_id },
                })
            )
            .await
        ),
        "entry_already_reversed"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "reversal",
                    "rationale": "Trying to reverse a reversing journal entry.",
                    "payload": { "journal_entry_id": reversal_id },
                })
            )
            .await
        ),
        "cannot_reverse_reversal"
    );

    // 3. Foreign company entry -> not_found.
    let other_company = app.company(&owner).await;
    app.open_books(&owner, other_company, "2026-01-01").await;
    let o_bank = create_account(&app, &owner, other_company, "1010", "Cash", "asset").await;
    let o_exp = create_account(&app, &owner, other_company, "5010", "Exp", "expense").await;
    let foreign_id = post_simple_entry(&app, &owner, other_company, o_exp, o_bank, "2026-01-10", "Foreign", 500).await;
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "reversal",
                    "rationale": "Attempting cross-company reversal proposal.",
                    "payload": { "journal_entry_id": foreign_id },
                })
            )
            .await
        ),
        "not_found"
    );

    // 4. Stale approval: target reversed directly between create and approve -> failed with entry_already_reversed.
    let e2 = post_simple_entry(&app, &owner, company, expense, bank, "2026-01-16", "Second", 2_000).await;
    let p_stale_rev = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "reversal",
                "rationale": "Proposing reversal before owner reverses it directly.",
                "payload": { "journal_entry_id": e2 },
            }),
        )
        .await,
    );
    let p_stale_rev_id: Uuid = p_stale_rev["proposal"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": e2 }))
            .await,
    );

    let failed_rev = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": p_stale_rev_id }))
            .await,
    );
    assert_eq!(failed_rev["proposal"]["status"], "failed");
    assert_eq!(
        failed_rev["proposal"]["result"]["error"]["code"],
        "entry_already_reversed"
    );

    // 5. Stale approval: period closed between create and approve -> failed with period_not_open,
    //    and proposing reversal on an entry in a closed period is refused at proposal time.
    let e3 = post_simple_entry(&app, &owner, company, expense, bank, "2026-01-17", "Third", 1_500).await;
    let p_closed = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "reversal",
                "rationale": "Proposing reversal before January period is closed.",
                "payload": { "journal_entry_id": e3 },
            }),
        )
        .await,
    );
    let p_closed_id: Uuid = p_closed["proposal"]["id"].as_str().unwrap().parse().unwrap();

    let periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    let jan_id: Uuid = periods["periods"][0]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": jan_id })).await);

    let failed_closed = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": p_closed_id }))
            .await,
    );
    assert_eq!(failed_closed["proposal"]["status"], "failed");
    assert_eq!(failed_closed["proposal"]["result"]["error"]["code"], "period_not_open");

    // Proposing a new reversal into the closed period is also refused at proposal time.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "reversal",
                    "rationale": "Proposing reversal after January period is closed.",
                    "payload": { "journal_entry_id": e3 },
                })
            )
            .await
        ),
        "period_not_open"
    );
}

#[tokio::test]
async fn closing_entry_proposal_matches_rails_specs_and_report_semantics() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let owner_id = person_id(&owner);
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-12-01").await;
    // Open January 2026 period for the 2026-01-01 closing entry (approval never creates periods).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );

    let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
    let revenue = create_account(&app, &owner, company, "4010", "Rent Income", "revenue").await;
    let expense = create_account(&app, &owner, company, "5010", "Repairs", "expense").await;
    let capital_a = create_account(&app, &owner, company, "3240", "Capital A", "equity").await;
    let capital_b = create_account(&app, &owner, company, "3250", "Capital B", "equity").await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    // Prior-year activity (matches closing_entry_spec.rb): $1,000 revenue, $400 expense -> NI $600.
    post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-15", "Dec rent", 100_000).await;
    post_simple_entry(
        &app,
        &owner,
        company,
        expense,
        cash,
        "2025-12-20",
        "Dec repairs",
        40_000,
    )
    .await;

    // Agent still cannot create a closing draft directly or smuggle closing via journal_entry proposal.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "journal.create",
                json!({
                    "entry_date": "2026-01-01",
                    "entry_type": "closing",
                    "lines": [
                        { "account_id": revenue, "side": "debit", "amount": 100_000 },
                        { "account_id": expense, "side": "credit", "amount": 40_000 },
                        { "account_id": capital_a, "side": "credit", "amount": 60_000 },
                    ]
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "journal_entry",
                    "rationale": "Attempting to smuggle closing entry_type through journal_entry kind.",
                    "payload": {
                        "entry_date": "2026-01-01",
                        "entry_type": "closing",
                        "lines": [
                            { "account_id": revenue, "side": "debit", "amount": 100_000 },
                            { "account_id": expense, "side": "credit", "amount": 40_000 },
                            { "account_id": capital_a, "side": "credit", "amount": 60_000 },
                        ]
                    }
                })
            )
            .await
        ),
        "invalid_input"
    );

    // Propose closing entry: omit entry_date (defaults to 2026-01-01) and mix account_number + account_id.
    let created = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "title": "Close 2025 into partner capital",
                "rationale": "Close 2025 P&L into partner capital per operating agreement.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [
                        { "account_number": "3240", "percent": "50" },
                        { "account_id": capital_b, "percent": "50.000" },
                    ]
                }
            }),
        )
        .await,
    );

    assert_eq!(created["net_income"], 60_000);
    assert_eq!(created["line_count"], 4);

    let prop = &created["proposal"];
    let prop_id: Uuid = prop["id"].as_str().unwrap().parse().unwrap();
    // Stored as a journal_entry proposal with entry_type: closing.
    assert_eq!(prop["kind"], "journal_entry");
    assert_eq!(prop["status"], "pending");
    assert_eq!(prop["payload"]["entry_type"], "closing");
    assert_eq!(prop["payload"]["entry_date"], "2026-01-01");
    assert_eq!(
        prop["payload"]["memo"],
        "2025 year-end close: income to equity (3240 50%, 3250 50%)"
    );
    assert_eq!(prop["preview"]["net_income"], 60_000);
    assert_eq!(prop["preview"]["line_count"], 4);

    let preview_lines = prop["preview"]["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(preview_lines.len(), 4);
    let rev_line = preview_lines.iter().find(|l| l["account_number"] == "4010").unwrap();
    assert_eq!(rev_line["side"], "debit");
    assert_eq!(rev_line["amount"], 100_000);
    let exp_line = preview_lines.iter().find(|l| l["account_number"] == "5010").unwrap();
    assert_eq!(exp_line["side"], "credit");
    assert_eq!(exp_line["amount"], 40_000);
    let eq_credit_sum: i64 = preview_lines
        .iter()
        .filter(|l| l["account_number"].as_str().unwrap().starts_with("32"))
        .map(|l| {
            assert_eq!(l["side"], "credit");
            l["amount"].as_i64().unwrap()
        })
        .sum();
    assert_eq!(eq_credit_sum, 60_000);

    // Nothing posted before approval.
    let before_entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert_eq!(before_entries["journal_entries"].as_array().unwrap().len(), 2);

    // Owner approves -> posts closing entry.
    let approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    let closing_je_id: Uuid = approved["proposal"]["result"]["journal_entry_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let closing_je = TestApp::ok(
        app.run(&owner, company, "journal.get", json!({ "id": closing_je_id }))
            .await,
    );
    assert_eq!(closing_je["journal_entry"]["status"], "posted");
    assert_eq!(closing_je["journal_entry"]["entry_type"], "closing");
    assert_eq!(closing_je["journal_entry"]["entry_date"], "2026-01-01");
    assert_eq!(closing_je["journal_entry"]["created_by"], owner_id.to_string());

    // Real 2026 activity: $250 revenue (matches closing_entry_spec.rb).
    post_simple_entry(&app, &owner, company, cash, revenue, "2026-01-10", "Jan rent", 25_000).await;

    // P&L for the new year excludes the closing entry.
    let pl_2026 = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(pl_2026["revenue_total"], 25_000);
    assert_eq!(pl_2026["expense_total"], 0);
    assert_eq!(pl_2026["net_income"], 25_000);

    // P&L for the closed year is unchanged.
    let pl_2025 = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.profit_loss",
            json!({ "from": "2025-12-01", "to": "2025-12-31" }),
        )
        .await,
    );
    assert_eq!(pl_2025["revenue_total"], 100_000);
    assert_eq!(pl_2025["expense_total"], 40_000);
    assert_eq!(pl_2025["net_income"], 60_000);

    // Balance sheet after close shows closed income in equity, not current earnings.
    let bs = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.balance_sheet",
            json!({ "as_of": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(bs["in_balance"], true);
    assert_eq!(bs["current_earnings"], 25_000);
    assert_eq!(bs["equity_total"], 60_000);
    let cap_a_bs = bs["equity"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_number"] == "3240")
        .unwrap();
    assert_eq!(cap_a_bs["balance"], 30_000);
    let cap_b_bs = bs["equity"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_number"] == "3250")
        .unwrap();
    assert_eq!(cap_b_bs["balance"], 30_000);

    // Trial balance on 2026-01-05 shows prior-year P&L accounts zeroed.
    let tb = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.trial_balance",
            json!({ "as_of": "2026-01-05" }),
        )
        .await,
    );
    assert_eq!(tb["in_balance"], true);
    for acct_num in ["4010", "5010"] {
        let row = tb["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["account_number"] == acct_num)
            .unwrap();
        assert_eq!(row["balance"], 0, "{acct_num} should net to zero after close");
    }

    // Re-closing through 2026-01-05 (after the closing entry and before 2026-01-10) yields nothing_to_close.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Attempting to close an already-closed period.",
                    "payload": {
                        "close_date": "2026-01-05",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                })
            )
            .await
        ),
        "nothing_to_close"
    );
}

#[tokio::test]
async fn closing_entry_rounding_negative_income_and_validation_refusals() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, agent, _, bank, expense) = setup_books(&app).await;
    let revenue = create_account(&app, &owner, company, "4010", "Sales", "revenue").await;
    let eq_a = create_account(&app, &owner, company, "3100", "Partner A", "equity").await;
    let eq_b = create_account(&app, &owner, company, "3200", "Partner B", "equity").await;
    let eq_c = create_account(&app, &owner, company, "3300", "Partner C", "equity").await;

    // 1. Nothing to close before any P&L activity.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Attempting to close before any revenue or expense exists.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "splits": [{ "account_number": "3100", "percent": "100" }],
                    }
                })
            )
            .await
        ),
        "nothing_to_close"
    );

    // Post $1.00 revenue so 33.333 / 33.333 / 33.334 allocates 33 / 33 / 34.
    post_simple_entry(&app, &owner, company, bank, revenue, "2026-01-10", "Tiny sale", 100).await;

    // 2. Splits summing != 100 -> splits_must_total_100.
    for bad_splits in [
        json!([]),
        json!([{ "account_number": "3100", "percent": "60" }]),
        json!([
            { "account_number": "3100", "percent": "33.333" },
            { "account_number": "3200", "percent": "33.333" },
            { "account_number": "3300", "percent": "33.333" },
        ]),
        json!([
            { "account_number": "3100", "percent": "50" },
            { "account_number": "3200", "percent": "50.001" },
        ]),
    ] {
        assert_eq!(
            code(
                app.run(
                    &agent,
                    company,
                    "proposal.create",
                    json!({
                        "kind": "closing_entry",
                        "rationale": "Testing invalid split sum refusal.",
                        "payload": {
                            "close_date": "2026-01-31",
                            "splits": bad_splits,
                        }
                    })
                )
                .await
            ),
            "splits_must_total_100"
        );
    }

    // 3. Float percent or >3 decimals -> invalid_input; zero split -> invalid_split_percent.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Testing float percent refusal.",
                    "payload": {
                        "close_date": "2026-01-31",
                        "splits": [{ "account_number": "3100", "percent": 100.0 }],
                    }
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Testing more than 3 decimal places refusal.",
                    "payload": {
                        "close_date": "2026-01-31",
                        "splits": [
                            { "account_number": "3100", "percent": "50.0001" },
                            { "account_number": "3200", "percent": "49.9999" },
                        ],
                    }
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Testing zero percent split refusal.",
                    "payload": {
                        "close_date": "2026-01-31",
                        "splits": [
                            { "account_number": "3100", "percent": "100" },
                            { "account_number": "3200", "percent": "0" },
                        ],
                    }
                })
            )
            .await
        ),
        "invalid_split_percent"
    );

    // 4. Non-equity split account -> split_not_equity; missing account -> account_not_found.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Attempting to allocate closing net income to Checking asset.",
                    "payload": {
                        "close_date": "2026-01-31",
                        "splits": [{ "account_number": "1010", "percent": "100" }],
                    }
                })
            )
            .await
        ),
        "split_not_equity"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Attempting to allocate closing net income to nonexistent account.",
                    "payload": {
                        "close_date": "2026-01-31",
                        "splits": [{ "account_number": "9999", "percent": "100" }],
                    }
                })
            )
            .await
        ),
        "account_not_found"
    );

    // 5. 3-way split 33.333 / 33.333 / 33.334 on 100 cents -> 33 / 33 / 34.
    let split3 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Three-way partner split testing exact thousandths and last-split rounding.",
                "payload": {
                    "close_date": "2026-01-15",
                    "entry_date": "2026-01-15",
                    "splits": [
                        { "account_id": eq_a, "percent": "33.333" },
                        { "account_id": eq_b, "percent": "33.333" },
                        { "account_id": eq_c, "percent": "33.334" },
                    ],
                }
            }),
        )
        .await,
    );
    assert_eq!(split3["net_income"], 100);
    assert_eq!(split3["line_count"], 4);
    assert_eq!(
        split3["proposal"]["payload"]["memo"],
        "2026 year-end close: income to equity (3100 33.333%, 3200 33.333%, 3300 33.334%)"
    );
    let p_lines = split3["proposal"]["payload"]["lines"].as_array().unwrap();
    assert_eq!(p_lines[1]["account_id"], eq_a.to_string());
    assert_eq!(p_lines[1]["side"], "credit");
    assert_eq!(p_lines[1]["amount"], 33);
    assert_eq!(p_lines[2]["account_id"], eq_b.to_string());
    assert_eq!(p_lines[2]["side"], "credit");
    assert_eq!(p_lines[2]["amount"], 33);
    assert_eq!(p_lines[3]["account_id"], eq_c.to_string());
    assert_eq!(p_lines[3]["side"], "credit");
    assert_eq!(p_lines[3]["amount"], 34);

    // Approve and post it (closes FY 2026), then post a $5.00 expense in FY 2027 -> negative net income (-500).
    let split3_id: Uuid = split3["proposal"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": split3_id }))
            .await,
    );

    post_simple_entry(&app, &owner, company, expense, bank, "2027-01-20", "Loss exp", 500).await;

    let loss_prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Closing net loss debits equity accounts.",
                "payload": {
                    "close_date": "2027-01-25",
                    "entry_date": "2027-01-25",
                    "memo": "Custom loss close",
                    "splits": [{ "account_number": "3100", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    assert_eq!(loss_prop["net_income"], -500);
    assert_eq!(loss_prop["line_count"], 2);
    assert_eq!(loss_prop["proposal"]["payload"]["memo"], "Custom loss close");
    let loss_lines = loss_prop["proposal"]["payload"]["lines"].as_array().unwrap();
    assert_eq!(loss_lines[0]["account_id"], expense.to_string());
    assert_eq!(loss_lines[0]["side"], "credit");
    assert_eq!(loss_lines[0]["amount"], 500);
    assert_eq!(loss_lines[1]["account_id"], eq_a.to_string());
    assert_eq!(loss_lines[1]["side"], "debit");
    assert_eq!(loss_lines[1]["amount"], 500);

    let loss_id: Uuid = loss_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();
    let loss_approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": loss_id }))
            .await,
    );
    assert_eq!(loss_approved["proposal"]["status"], "approved");

    // 6. Closed target period on entry_date (FY 2028): refused at proposal time AND revalidated at approval time.
    let feb = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2028", "start_date": "2028-02-01", "end_date": "2028-02-29" }),
        )
        .await,
    );
    let feb_id: Uuid = feb["period"]["id"].as_str().unwrap().parse().unwrap();
    post_simple_entry(
        &app,
        &owner,
        company,
        bank,
        revenue,
        "2028-01-28",
        "Late Jan sale",
        2_000,
    )
    .await;

    let close_feb_prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close late Jan revenue into February before February closes.",
                "payload": {
                    "close_date": "2028-01-31",
                    "entry_date": "2028-02-01",
                    "splits": [{ "account_number": "3100", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let close_feb_id: Uuid = close_feb_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Close February before approval -> approval fails with period_not_open.
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": feb_id })).await);
    let failed_close = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": close_feb_id }))
            .await,
    );
    assert_eq!(failed_close["proposal"]["status"], "failed");
    assert_eq!(failed_close["proposal"]["result"]["error"]["code"], "period_not_open");

    // Proposing a new closing entry directly into closed February is refused at proposal time.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Attempting to propose closing entry into already-closed February.",
                    "payload": {
                        "close_date": "2028-01-31",
                        "entry_date": "2028-02-01",
                        "splits": [{ "account_number": "3100", "percent": "100" }],
                    }
                })
            )
            .await
        ),
        "period_not_open"
    );
}

/// A year can be closed only once: a closing entry dated the day after the close
/// date is invisible to the trial balance through the close date, so both
/// `proposal.create` and `proposal.approve` check for a live closing entry.
#[tokio::test]
async fn closing_entry_refuses_to_close_the_same_year_twice() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-12-01").await;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );
    let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
    let revenue = create_account(&app, &owner, company, "4010", "Rent Income", "revenue").await;
    create_account(&app, &owner, company, "3240", "Capital A", "equity").await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-15", "Dec rent", 100_000).await;

    let propose = || {
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close 2025 into capital.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }]
                }
            }),
        )
    };

    // Two pending proposals for the same year.
    let first = TestApp::ok(propose().await);
    let second = TestApp::ok(propose().await);
    let first_id = first["proposal"]["id"].as_str().unwrap().to_owned();
    let second_id = second["proposal"]["id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": first_id }))
            .await,
    );

    // Approving the second would close 2025 again: execution fails and is recorded.
    let second_result = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": second_id }))
            .await,
    );
    assert_eq!(second_result["proposal"]["status"], "failed");
    assert_eq!(
        second_result["proposal"]["result"]["error"]["code"],
        "closing_entry_exists"
    );

    // A fresh proposal is refused up front.
    assert_eq!(code(propose().await), "closing_entry_exists");
}

/// Issue #272 part 2: Closing entry proposals store `close_date`, `net_income`,
/// and `pl_nets_sha256`; on approval, if any P&L balance through `close_date`
/// changed (including net-income-neutral reclassifications), approval fails
/// with `closing_entry_stale` and tells the reviewer to re-propose. Activity
/// after `close_date` or balance-sheet-only entries do not stale the proposal.
#[tokio::test]
async fn closing_entry_refuses_stale_proposal_when_pl_changes_before_approval() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-12-01").await;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );

    let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
    let loan = create_account(&app, &owner, company, "2010", "Line of Credit", "liability").await;
    let revenue = create_account(&app, &owner, company, "4010", "Service Income", "revenue").await;
    let exp_a = create_account(&app, &owner, company, "5010", "Repairs", "expense").await;
    let exp_b = create_account(&app, &owner, company, "5020", "Supplies", "expense").await;
    create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-10", "Dec sales", 100_000).await;
    post_simple_entry(&app, &owner, company, exp_a, cash, "2025-12-15", "Dec repairs", 30_000).await;

    // 1. Propose closing entry; payload stores close_date, net_income, and pl_nets_sha256.
    let prop1 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close FY 2025 P&L into retained earnings.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    assert_eq!(prop1["proposal"]["payload"]["close_date"], "2025-12-31");
    assert_eq!(prop1["proposal"]["payload"]["net_income"], 70_000);
    assert_eq!(
        prop1["proposal"]["payload"]["pl_nets_sha256"].as_str().unwrap().len(),
        64
    );
    let prop1_id: Uuid = prop1["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Post additional revenue on or before close_date -> prop1 becomes stale.
    post_simple_entry(
        &app,
        &owner,
        company,
        cash,
        revenue,
        "2025-12-28",
        "Late Dec sale",
        25_000,
    )
    .await;

    let failed1 = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop1_id }))
            .await,
    );
    assert_eq!(failed1["proposal"]["status"], "failed");
    assert_eq!(failed1["proposal"]["result"]["error"]["code"], "closing_entry_stale");
    assert!(
        failed1["proposal"]["result"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("re-propose")
    );
    // No closing entry was posted.
    let entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert!(
        entries["journal_entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["entry_type"] != "closing")
    );

    // 2. Re-propose, then post a net-income-neutral reclassification between exp_a and exp_b on 2025-12-29.
    let prop2 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Re-proposed FY 2025 close after late Dec sale.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    assert_eq!(prop2["net_income"], 95_000);
    let prop2_id: Uuid = prop2["proposal"]["id"].as_str().unwrap().parse().unwrap();

    post_simple_entry(
        &app,
        &owner,
        company,
        exp_b,
        exp_a,
        "2025-12-29",
        "Reclass repairs to supplies",
        10_000,
    )
    .await;

    let failed2 = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop2_id }))
            .await,
    );
    assert_eq!(failed2["proposal"]["status"], "failed");
    assert_eq!(failed2["proposal"]["result"]["error"]["code"], "closing_entry_stale");

    // 3. Re-propose again; posting a new-year entry (after close_date) and a balance-sheet-only entry
    //    on or before close_date does NOT stale the proposal, and approval zeroes every P&L account.
    let prop3 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Re-proposed FY 2025 close after expense reclassification.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let prop3_id: Uuid = prop3["proposal"]["id"].as_str().unwrap().parse().unwrap();

    post_simple_entry(&app, &owner, company, cash, loan, "2025-12-30", "Loan draw", 50_000).await;
    post_simple_entry(
        &app,
        &owner,
        company,
        cash,
        revenue,
        "2026-01-10",
        "Jan 2026 sale",
        15_000,
    )
    .await;

    let approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop3_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");

    // All 2025 P&L accounts net to zero as of 2026-01-05 (after closing entry, before 2026-01-10).
    let tb = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.trial_balance",
            json!({ "as_of": "2026-01-05" }),
        )
        .await,
    );
    for acct_num in ["4010", "5010", "5020"] {
        let row = tb["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["account_number"] == acct_num)
            .unwrap();
        assert_eq!(row["balance"], 0, "{acct_num} should be zeroed by fresh closing entry");
    }
}

/// Issue #272 part 3: One duplicate-closing rule for the fiscal year, applied
/// at both prepare and approve regardless of whether the closing entry is dated
/// on `close_date` or the day after, covering both draft and posted closing
/// entries and respecting `fiscal_year_start_month`.
#[tokio::test]
async fn closing_entry_duplicate_guard_enforces_one_per_fiscal_year_across_dates() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;

    // ── Subtest A: Approve Jan 1 first, then Dec 31 proposal fails on approve AND on prepare ──
    {
        let company = app.company(&owner).await;
        app.open_books(&owner, company, "2025-12-01").await;
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
            )
            .await,
        );
        let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
        let revenue = create_account(&app, &owner, company, "4010", "Rent Income", "revenue").await;
        create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
        let (agent, _) = app
            .agent(company, &owner, &[Permission::Read, Permission::Prepare])
            .await;
        post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-15", "Dec rent", 100_000).await;

        let p_on_close = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2025 on close_date itself.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "entry_date": "2025-12-31",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        let p_day_after = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2025 on default next day.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        let on_close_id: Uuid = p_on_close["proposal"]["id"].as_str().unwrap().parse().unwrap();
        let day_after_id: Uuid = p_day_after["proposal"]["id"].as_str().unwrap().parse().unwrap();

        // Approve the 2026-01-01 closing entry first.
        let approved_jan1 = TestApp::ok(
            app.run(&owner, company, "proposal.approve", json!({ "id": day_after_id }))
                .await,
        );
        let jan1_je_id: Uuid = approved_jan1["proposal"]["result"]["journal_entry_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // Approving the competing 2025-12-31 proposal (one day earlier) MUST fail with closing_entry_exists.
        let failed_dec31 = TestApp::ok(
            app.run(&owner, company, "proposal.approve", json!({ "id": on_close_id }))
                .await,
        );
        assert_eq!(failed_dec31["proposal"]["status"], "failed");
        assert_eq!(
            failed_dec31["proposal"]["result"]["error"]["code"],
            "closing_entry_exists"
        );

        // Preparing a fresh proposal dated ON close_date (2025-12-31) MUST be refused up front.
        assert_eq!(
            code(
                app.run(
                    &agent,
                    company,
                    "proposal.create",
                    json!({
                        "kind": "closing_entry",
                        "rationale": "Attempting second close dated on close_date.",
                        "payload": {
                            "close_date": "2025-12-31",
                            "entry_date": "2025-12-31",
                            "splits": [{ "account_number": "3240", "percent": "100" }],
                        }
                    }),
                )
                .await
            ),
            "closing_entry_exists"
        );

        // Reversing the 2026-01-01 closing entry clears the guard and allows re-closing FY 2025.
        TestApp::ok(
            app.confirm(&owner, company, "journal.reverse", json!({ "id": jan1_je_id }))
                .await,
        );
        let reopened_prop = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Re-close FY 2025 after reversing prior closing entry.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "entry_date": "2025-12-31",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        let reopened_id: Uuid = reopened_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();
        let reopened_approved = TestApp::ok(
            app.run(&owner, company, "proposal.approve", json!({ "id": reopened_id }))
                .await,
        );
        assert_eq!(reopened_approved["proposal"]["status"], "approved");
    }

    // ── Subtest B: Approve Dec 31 first, then Jan 1 proposal fails on approve AND both dates refused on prepare ──
    {
        let company = app.company(&owner).await;
        app.open_books(&owner, company, "2025-12-01").await;
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
            )
            .await,
        );
        let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
        let revenue = create_account(&app, &owner, company, "4010", "Rent Income", "revenue").await;
        create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
        let (agent, _) = app
            .agent(company, &owner, &[Permission::Read, Permission::Prepare])
            .await;
        post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-15", "Dec rent", 100_000).await;

        let p_on_close = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2025 on Dec 31.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "entry_date": "2025-12-31",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        let p_day_after = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2025 on Jan 1.",
                    "payload": {
                        "close_date": "2025-12-31",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        let on_close_id: Uuid = p_on_close["proposal"]["id"].as_str().unwrap().parse().unwrap();
        let day_after_id: Uuid = p_day_after["proposal"]["id"].as_str().unwrap().parse().unwrap();

        // Approve Dec 31 first.
        TestApp::ok(
            app.run(&owner, company, "proposal.approve", json!({ "id": on_close_id }))
                .await,
        );

        // Approving the competing Jan 1 proposal fails with closing_entry_exists (not stale).
        let failed_jan1 = TestApp::ok(
            app.run(&owner, company, "proposal.approve", json!({ "id": day_after_id }))
                .await,
        );
        assert_eq!(failed_jan1["proposal"]["status"], "failed");
        assert_eq!(
            failed_jan1["proposal"]["result"]["error"]["code"],
            "closing_entry_exists"
        );

        // Fresh proposals for either date are refused up front with closing_entry_exists.
        for entry_date in ["2025-12-31", "2026-01-01"] {
            assert_eq!(
                code(
                    app.run(
                        &agent,
                        company,
                        "proposal.create",
                        json!({
                            "kind": "closing_entry",
                            "rationale": "Attempting duplicate close after Dec 31 close posted.",
                            "payload": {
                                "close_date": "2025-12-31",
                                "entry_date": entry_date,
                                "splits": [{ "account_number": "3240", "percent": "100" }],
                            }
                        }),
                    )
                    .await
                ),
                "closing_entry_exists"
            );
        }
    }

    // ── Subtest C: Live DRAFT closing entry blocks prepare for the same fiscal year ──
    {
        let company = app.company(&owner).await;
        app.open_books(&owner, company, "2025-12-01").await;
        let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
        let revenue = create_account(&app, &owner, company, "4010", "Sales", "revenue").await;
        let equity = create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
        let (agent, _) = app
            .agent(company, &owner, &[Permission::Read, Permission::Prepare])
            .await;
        let dec_entry = post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-15", "Dec sale", 50_000).await;
        let dec_period_id: Uuid = TestApp::ok(
            app.run(&owner, company, "journal.get", json!({ "id": dec_entry }))
                .await,
        )["journal_entry"]["period_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // Insert a live draft closing entry dated 2025-12-31.
        {
            let mut tx = app.store.begin(company).await.unwrap();
            let draft_id = visibooks_store::new_id();
            sqlx::query(
                "INSERT INTO journal_entries (id, company_id, period_id, entry_date, memo, status, entry_type, source, kind, edit_revision, created_at, updated_at)
                 VALUES ($1, $2, $3, '2025-12-31', 'Draft close', 'draft', 'closing', 'manual', 'normal', 0, $4, $4)",
            )
            .bind(draft_id)
            .bind(company)
            .bind(dec_period_id)
            .bind(app.now())
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, 'debit', 50000, 1, $6, $6),
                        ($5, $2, $3, $7, 'credit', 50000, 2, $6, $6)",
            )
            .bind(visibooks_store::new_id())
            .bind(company)
            .bind(draft_id)
            .bind(revenue)
            .bind(visibooks_store::new_id())
            .bind(app.now())
            .bind(equity)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }

        for entry_date in ["2025-12-31", "2026-01-01"] {
            assert_eq!(
                code(
                    app.run(
                        &agent,
                        company,
                        "proposal.create",
                        json!({
                            "kind": "closing_entry",
                            "rationale": "Attempting close while a draft closing entry exists.",
                            "payload": {
                                "close_date": "2025-12-31",
                                "entry_date": entry_date,
                                "splits": [{ "account_number": "3240", "percent": "100" }],
                            }
                        }),
                    )
                    .await
                ),
                "closing_entry_exists"
            );
        }
    }

    // ── Subtest D: Non-calendar fiscal year (July 1 - June 30) ──
    {
        let company = {
            let mut tx = app.store.begin_unscoped().await.unwrap();
            let c = visibooks_store::access::create_company_with_options(
                &mut tx,
                "Northwind FY7 LLC",
                "USD",
                7,
                person_id(&owner),
                app.now(),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            c.id
        };
        app.open_books(&owner, company, "2025-06-01").await;
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "July 2025", "start_date": "2025-07-01", "end_date": "2025-07-31" }),
            )
            .await,
        );
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "June 2026", "start_date": "2026-06-01", "end_date": "2026-06-30" }),
            )
            .await,
        );
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "July 2026", "start_date": "2026-07-01", "end_date": "2026-07-31" }),
            )
            .await,
        );
        let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
        let revenue = create_account(&app, &owner, company, "4010", "Sales", "revenue").await;
        create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
        let (agent, _) = app
            .agent(company, &owner, &[Permission::Read, Permission::Prepare])
            .await;

        // Close FY 2024-2025 (ends 2025-06-30) with default entry_date 2025-07-01.
        post_simple_entry(&app, &owner, company, cash, revenue, "2025-06-15", "FY25 sale", 40_000).await;
        let fy25 = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2024-2025 on default July 1.",
                    "payload": {
                        "close_date": "2025-06-30",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        TestApp::ok(
            app.run(
                &owner,
                company,
                "proposal.approve",
                json!({ "id": fy25["proposal"]["id"] }),
            )
            .await,
        );

        // Next fiscal year (FY 2025-2026, ending 2026-06-30) is NOT blocked by 2025-07-01.
        post_simple_entry(&app, &owner, company, cash, revenue, "2026-06-15", "FY26 sale", 60_000).await;
        let fy26 = TestApp::ok(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Close FY 2025-2026 on June 30.",
                    "payload": {
                        "close_date": "2026-06-30",
                        "entry_date": "2026-06-30",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await,
        );
        TestApp::ok(
            app.run(
                &owner,
                company,
                "proposal.approve",
                json!({ "id": fy26["proposal"]["id"] }),
            )
            .await,
        );

        // Closing FY 2025-2026 again on 2026-07-01 IS blocked.
        assert_eq!(
            code(
                app.run(
                    &agent,
                    company,
                    "proposal.create",
                    json!({
                        "kind": "closing_entry",
                        "rationale": "Attempting duplicate close of FY 2025-2026 on July 1.",
                        "payload": {
                            "close_date": "2026-06-30",
                            "splits": [{ "account_number": "3240", "percent": "100" }],
                        }
                    }),
                )
                .await
            ),
            "closing_entry_exists"
        );
    }
}

/// Issue #282 part 1: Closing metadata (`closing_close_date`, `closing_pl_nets_sha256`)
/// is carried onto closing journal entry drafts and rechecked by `journal.post`
/// through the shared snapshot helper, refusing with `closing_entry_stale` if
/// P&L inputs through `close_date` changed before posting and succeeding when
/// inputs are unchanged.
#[tokio::test]
async fn closing_draft_rechecks_staleness_on_journal_post() {
    use chrono::NaiveDate;
    use visibooks_domain::Cents;
    use visibooks_domain::ledger::{EntryKind, EntrySource, EntryType, Side};
    use visibooks_store::journal::{self as store_journal, NewClosingMetadata, NewJournalEntry, NewJournalLine};

    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-12-01").await;
    let jan_period: Uuid = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    )["period"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
    let loan = create_account(&app, &owner, company, "2010", "Operating Line", "liability").await;
    let revenue = create_account(&app, &owner, company, "4010", "Service Income", "revenue").await;
    let exp_a = create_account(&app, &owner, company, "5010", "Repairs", "expense").await;
    let exp_b = create_account(&app, &owner, company, "5020", "Supplies", "expense").await;
    let equity = create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    post_simple_entry(&app, &owner, company, cash, revenue, "2025-12-10", "Dec sales", 100_000).await;
    post_simple_entry(&app, &owner, company, exp_a, cash, "2025-12-15", "Dec repairs", 30_000).await;

    // 1. Propose closing entry -> payload carries close_date and pl_nets_sha256,
    //    and preview journal_entry already carries the stamped metadata.
    let prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close FY 2025 into retained earnings.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let sha1 = prop["proposal"]["payload"]["pl_nets_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        prop["proposal"]["preview"]["journal_entry"]["closing_close_date"],
        "2025-12-31"
    );
    assert_eq!(
        prop["proposal"]["preview"]["journal_entry"]["closing_pl_nets_sha256"],
        sha1
    );

    // Create a closing draft stamped with (close_date, pl_nets_sha256) matching the proposal.
    let stale_draft_id = {
        let mut tx = app.store.begin(company).await.unwrap();
        let (entry, _) = store_journal::create_with_closing_metadata_returning_line_ids(
            &mut tx,
            company,
            NewJournalEntry {
                period_id: jan_period,
                entry_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                memo: Some("2025 year-end close"),
                entry_type: EntryType::Closing,
                source: EntrySource::Manual,
                kind: EntryKind::Normal,
                contact_id: None,
                csv_upload_id: None,
                created_by: Some(person_id(&owner)),
            },
            &[
                NewJournalLine {
                    account_id: revenue,
                    side: Side::Debit,
                    amount: Cents(100_000),
                    memo: None,
                    contact_id: None,
                    position: 1,
                },
                NewJournalLine {
                    account_id: exp_a,
                    side: Side::Credit,
                    amount: Cents(30_000),
                    memo: None,
                    contact_id: None,
                    position: 2,
                },
                NewJournalLine {
                    account_id: equity,
                    side: Side::Credit,
                    amount: Cents(70_000),
                    memo: None,
                    contact_id: None,
                    position: 3,
                },
            ],
            Some(NewClosingMetadata {
                close_date: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
                pl_nets_sha256: &sha1,
            }),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        entry.id
    };

    // Closing draft cannot have its entry_type changed or its digest tampered with via SQL.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "journal.update",
                json!({ "id": stale_draft_id, "entry_type": "standard" }),
            )
            .await
        ),
        "closing_entry_type_immutable"
    );
    // Its accounts, sides and amounts cannot be edited either: the post-time
    // recheck only compares the P&L digest, not the lines.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "journal.update",
                json!({
                    "id": stale_draft_id,
                    "lines": [
                        { "account_id": revenue, "side": "debit", "amount": 90_000 },
                        { "account_id": exp_a, "side": "credit", "amount": 30_000 },
                        { "account_id": equity, "side": "credit", "amount": 60_000 }
                    ]
                }),
            )
            .await
        ),
        "closing_entry_lines_immutable"
    );
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let err = sqlx::query(
            "UPDATE journal_entries SET closing_pl_nets_sha256 = NULL, closing_close_date = NULL WHERE id = $1",
        )
        .bind(stale_draft_id)
        .execute(&mut *tx)
        .await
        .expect_err("closing metadata on draft must be immutable");
        assert!(err.to_string().contains("closing entry metadata is immutable"));
        tx.rollback().await.ok();
    }

    // Post an unrelated income entry on or before close_date -> posting the closing draft MUST be refused.
    post_simple_entry(
        &app,
        &owner,
        company,
        cash,
        revenue,
        "2025-12-28",
        "Late Dec consulting",
        25_000,
    )
    .await;
    assert_eq!(
        code(
            app.run(&owner, company, "journal.post", json!({ "id": stale_draft_id }))
                .await
        ),
        "closing_entry_stale"
    );
    let still_draft = TestApp::ok(
        app.run(&owner, company, "journal.get", json!({ "id": stale_draft_id }))
            .await,
    );
    assert_eq!(still_draft["journal_entry"]["status"], "draft");

    // Delete the stale closing draft so we can re-propose with the new P&L balances.
    TestApp::ok(
        app.run(&owner, company, "journal.delete", json!({ "id": stale_draft_id }))
            .await,
    );

    // 2. Re-propose after late income, stamp a fresh closing draft, then post a net-income-neutral
    //    expense reclassification on or before close_date -> journal.post MUST refuse with closing_entry_stale.
    let prop2 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Re-proposed FY 2025 close after late Dec consulting.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let sha2 = prop2["proposal"]["payload"]["pl_nets_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(sha2, sha1);

    let reclass_draft_id = {
        let mut tx = app.store.begin(company).await.unwrap();
        let (entry, _) = store_journal::create_with_closing_metadata_returning_line_ids(
            &mut tx,
            company,
            NewJournalEntry {
                period_id: jan_period,
                entry_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                memo: Some("2025 year-end close v2"),
                entry_type: EntryType::Closing,
                source: EntrySource::Manual,
                kind: EntryKind::Normal,
                contact_id: None,
                csv_upload_id: None,
                created_by: Some(person_id(&owner)),
            },
            &[
                NewJournalLine {
                    account_id: revenue,
                    side: Side::Debit,
                    amount: Cents(125_000),
                    memo: None,
                    contact_id: None,
                    position: 1,
                },
                NewJournalLine {
                    account_id: exp_a,
                    side: Side::Credit,
                    amount: Cents(30_000),
                    memo: None,
                    contact_id: None,
                    position: 2,
                },
                NewJournalLine {
                    account_id: equity,
                    side: Side::Credit,
                    amount: Cents(95_000),
                    memo: None,
                    contact_id: None,
                    position: 3,
                },
            ],
            Some(NewClosingMetadata {
                close_date: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
                pl_nets_sha256: &sha2,
            }),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        entry.id
    };

    post_simple_entry(
        &app,
        &owner,
        company,
        exp_b,
        exp_a,
        "2025-12-29",
        "Reclass repairs to supplies",
        10_000,
    )
    .await;
    assert_eq!(
        code(
            app.run(&owner, company, "journal.post", json!({ "id": reclass_draft_id }))
                .await
        ),
        "closing_entry_stale"
    );
    TestApp::ok(
        app.run(&owner, company, "journal.delete", json!({ "id": reclass_draft_id }))
            .await,
    );

    // 3. Fresh closing draft with unchanged P&L inputs through close_date: posting a balance-sheet-only
    //    entry on 2025-12-30 and new-year revenue on 2026-01-10 leaves inputs unchanged, so journal.post succeeds!
    let prop3 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Re-proposed FY 2025 close after reclassification.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let sha3 = prop3["proposal"]["payload"]["pl_nets_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let fresh_draft_id = {
        let mut tx = app.store.begin(company).await.unwrap();
        let (entry, _) = store_journal::create_with_closing_metadata_returning_line_ids(
            &mut tx,
            company,
            NewJournalEntry {
                period_id: jan_period,
                entry_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                memo: Some("2025 year-end close v3"),
                entry_type: EntryType::Closing,
                source: EntrySource::Manual,
                kind: EntryKind::Normal,
                contact_id: None,
                csv_upload_id: None,
                created_by: Some(person_id(&owner)),
            },
            &[
                NewJournalLine {
                    account_id: revenue,
                    side: Side::Debit,
                    amount: Cents(125_000),
                    memo: None,
                    contact_id: None,
                    position: 1,
                },
                NewJournalLine {
                    account_id: exp_a,
                    side: Side::Credit,
                    amount: Cents(20_000),
                    memo: None,
                    contact_id: None,
                    position: 2,
                },
                NewJournalLine {
                    account_id: exp_b,
                    side: Side::Credit,
                    amount: Cents(10_000),
                    memo: None,
                    contact_id: None,
                    position: 3,
                },
                NewJournalLine {
                    account_id: equity,
                    side: Side::Credit,
                    amount: Cents(95_000),
                    memo: None,
                    contact_id: None,
                    position: 4,
                },
            ],
            Some(NewClosingMetadata {
                close_date: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
                pl_nets_sha256: &sha3,
            }),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        entry.id
    };

    post_simple_entry(&app, &owner, company, cash, loan, "2025-12-30", "Line draw", 40_000).await;
    post_simple_entry(
        &app,
        &owner,
        company,
        cash,
        revenue,
        "2026-01-10",
        "Jan 2026 sale",
        15_000,
    )
    .await;

    let posted = TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": fresh_draft_id }))
            .await,
    );
    assert_eq!(posted["journal_entry"]["status"], "posted");
    assert_eq!(posted["journal_entry"]["closing_close_date"], "2025-12-31");
    assert_eq!(posted["journal_entry"]["closing_pl_nets_sha256"], sha3);

    // 4. Reversing and re-closing via proposal.approve also stamps closing metadata onto the posted entry.
    TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": fresh_draft_id }))
            .await,
    );
    let prop4 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Approve full proposal flow and verify closing metadata.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let prop4_id: Uuid = prop4["proposal"]["id"].as_str().unwrap().parse().unwrap();
    let approved = TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": prop4_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    let approved_je_id: Uuid = approved["proposal"]["result"]["journal_entry_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let approved_je = TestApp::ok(
        app.run(&owner, company, "journal.get", json!({ "id": approved_je_id }))
            .await,
    );
    assert_eq!(approved_je["journal_entry"]["closing_close_date"], "2025-12-31");
    assert_eq!(approved_je["journal_entry"]["closing_pl_nets_sha256"], sha3);
}

/// Issue #282 part 2: Duplicate-closing check is strictly bounded to the fiscal
/// year of `close_date` (never extended past `next_fy_start` into the next
/// fiscal year), and closing entries dated outside `[close_date, close_date + 1]`
/// (or outside `(fy_start, next_fy_start]`) are refused with
/// `invalid_closing_entry_date`. Tested with a non-calendar fiscal year (July 1 - June 30).
#[tokio::test]
async fn closing_entry_window_bounded_to_fiscal_year_and_date_range_non_calendar() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let company = {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        let c = visibooks_store::access::create_company_with_options(
            &mut tx,
            "Cascadia Timber FY7 LLC",
            "USD",
            7,
            person_id(&owner),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        c.id
    };
    app.open_books(&owner, company, "2025-06-01").await;
    for (name, start, end) in [
        ("July 2025", "2025-07-01", "2025-07-31"),
        ("August 2025", "2025-08-01", "2025-08-31"),
        ("June 2026", "2026-06-01", "2026-06-30"),
        ("July 2026", "2026-07-01", "2026-07-31"),
    ] {
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": name, "start_date": start, "end_date": end }),
            )
            .await,
        );
    }

    let cash = create_account(&app, &owner, company, "1010", "Checking", "asset").await;
    let revenue = create_account(&app, &owner, company, "4010", "Sales", "revenue").await;
    create_account(&app, &owner, company, "3240", "Retained Earnings", "equity").await;
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    post_simple_entry(&app, &owner, company, cash, revenue, "2025-06-15", "FY25 sale", 40_000).await;
    post_simple_entry(&app, &owner, company, cash, revenue, "2026-06-15", "FY26 sale", 60_000).await;

    // 1. Out-of-range entry_date values for FY25 (close_date 2025-06-30; valid range 2025-06-30..=2025-07-01)
    //    are refused with invalid_closing_entry_date.
    for bad_entry_date in ["2025-06-29", "2025-07-02", "2025-08-15", "2026-06-30"] {
        assert_eq!(
            code(
                app.run(
                    &agent,
                    company,
                    "proposal.create",
                    json!({
                        "kind": "closing_entry",
                        "rationale": "Attempting out-of-range closing entry date.",
                        "payload": {
                            "close_date": "2025-06-30",
                            "entry_date": bad_entry_date,
                            "splits": [{ "account_number": "3240", "percent": "100" }],
                        }
                    }),
                )
                .await
            ),
            "invalid_closing_entry_date",
            "expected entry_date {bad_entry_date} to be refused"
        );
    }

    // 2. Close FY26 (2025-07-01..=2026-06-30) FIRST on 2026-07-01.
    let fy26 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close FY26 on July 1, 2026.",
                "payload": {
                    "close_date": "2026-06-30",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "proposal.approve",
            json!({ "id": fy26["proposal"]["id"] }),
        )
        .await,
    );

    // Proposing FY25 with entry_date past next_fy_start (2025-07-02 or 2026-07-01) is refused
    // with invalid_closing_entry_date (never colliding with FY26's closing entry).
    for past_next_fy in ["2025-07-02", "2026-07-01"] {
        assert_eq!(
            code(
                app.run(
                    &agent,
                    company,
                    "proposal.create",
                    json!({
                        "kind": "closing_entry",
                        "rationale": "Attempting FY25 close dated past FY26 start.",
                        "payload": {
                            "close_date": "2025-06-30",
                            "entry_date": past_next_fy,
                            "splits": [{ "account_number": "3240", "percent": "100" }],
                        }
                    }),
                )
                .await
            ),
            "invalid_closing_entry_date"
        );
    }

    // 3. Valid FY25 close (close_date 2025-06-30, entry_date 2025-07-01) is NOT blocked by FY26's close
    //    because the duplicate check is strictly bounded to FY25's window (2024-07-01, 2025-07-01].
    let fy25 = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "rationale": "Close FY25 on July 1, 2025.",
                "payload": {
                    "close_date": "2025-06-30",
                    "entry_date": "2025-07-01",
                    "splits": [{ "account_number": "3240", "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let fy25_approved = TestApp::ok(
        app.run(
            &owner,
            company,
            "proposal.approve",
            json!({ "id": fy25["proposal"]["id"] }),
        )
        .await,
    );
    assert_eq!(fy25_approved["proposal"]["status"], "approved");

    // 4. Attempting to close FY25 again on 2025-06-30 IS blocked with closing_entry_exists.
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "proposal.create",
                json!({
                    "kind": "closing_entry",
                    "rationale": "Duplicate FY25 close on June 30.",
                    "payload": {
                        "close_date": "2025-06-30",
                        "entry_date": "2025-06-30",
                        "splits": [{ "account_number": "3240", "percent": "100" }],
                    }
                }),
            )
            .await
        ),
        "closing_entry_exists"
    );
}

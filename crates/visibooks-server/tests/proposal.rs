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
                    "kind": "reversal",
                    "rationale": "Reversals belong to issue 37, not 36.",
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

    // --- Case 3: mid-execution failure during journal.post rolls back journal.create + auto-created period ---
    // Company with books NOT opened yet (ledger_start_date = NULL): journal.create
    // succeeds inside the savepoint (creating a draft AND auto-creating April 2026),
    // then journal.post fails with ledger_start_date_missing -> savepoint must roll back BOTH.
    let unopened = app.company(&owner).await;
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

    // Nothing partial survived: zero journal entries, zero auto-created periods, zero journal.created events.
    let u_entries = TestApp::ok(app.run(&owner, unopened, "journal.list", empty()).await);
    assert!(u_entries["journal_entries"].as_array().unwrap().is_empty());
    let u_periods = TestApp::ok(app.run(&owner, unopened, "period.list", empty()).await);
    assert!(u_periods["periods"].as_array().unwrap().is_empty());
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
    assert!(tool_names.contains(&"proposal_create"));
    assert!(tool_names.contains(&"proposal_list"));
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

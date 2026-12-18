mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_csv_feed(app: &TestApp, owner: &Actor, company: Uuid, gl_account: Uuid, name: &str) -> (Uuid, Uuid) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": name,
                "account_ids": [gl_account]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();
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
    at: chrono::DateTime<Utc>,
) -> Uuid {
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
            raw_payload: &json!({ "source_id": external_id }),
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

fn sample_pdf_b64(tag: &str) -> String {
    let bytes = format!("%PDF-1.4\n% {tag}\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF");
    BASE64_STANDARD.encode(bytes.as_bytes())
}

fn sample_png_b64() -> String {
    let bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D];
    BASE64_STANDARD.encode(bytes)
}

#[tokio::test]
async fn policy_lifecycle_state_rules_blanks_and_renewal() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // 1. Draft allows blanks (no placeholder values!).
    let blank_draft = TestApp::ok(app.run(&owner, c, "insurance_policy.create", empty()).await);
    let draft_id = blank_draft["company_policy"]["id"].as_str().unwrap().to_owned();
    assert_eq!(blank_draft["company_policy"]["status"], "draft");
    assert!(blank_draft["company_policy"]["policy_type"].is_null());
    assert!(blank_draft["company_policy"]["carrier_name"].is_null());
    assert!(blank_draft["company_policy"]["policy_number"].is_null());
    assert!(blank_draft["company_policy"]["effective_date"].is_null());
    assert!(blank_draft["company_policy"]["expiration_date"].is_null());
    assert!(blank_draft["company_policy"]["annual_premium_cents"].is_null());

    // Multiple blank drafts coexist without policy_number conflict.
    let draft_2 = TestApp::ok(app.run(&owner, c, "insurance_policy.create", empty()).await);
    let draft_2_id = draft_2["company_policy"]["id"].as_str().unwrap().to_owned();

    // Activating an incomplete draft is refused.
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.activate", json!({ "id": draft_id }))
                .await
        ),
        "incomplete_policy"
    );

    // Deleting a draft requires confirmation (Confirmed, person_only) and works on drafts.
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.delete", json!({ "id": draft_2_id }))
                .await
        ),
        "needs_confirmation"
    );
    let deleted = TestApp::ok(
        app.confirm(&owner, c, "insurance_policy.delete", json!({ "id": draft_2_id }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.get", json!({ "id": draft_2_id }))
                .await
        ),
        "not_found"
    );

    // Cannot cancel or renew a draft.
    assert_eq!(
        code(
            app.confirm(&owner, c, "insurance_policy.cancel", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_cancellable"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.renew", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_renewable"
    );

    // Invalid dates and non-positive premium refused on update.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.update",
                json!({
                    "id": draft_id,
                    "effective_date": "2026-04-01",
                    "expiration_date": "2026-04-01"
                })
            )
            .await
        ),
        "invalid_dates"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.update",
                json!({
                    "id": draft_id,
                    "annual_premium_cents": 0
                })
            )
            .await
        ),
        "invalid_annual_premium"
    );

    // Populate draft fields, limits, and ISO endorsements, then activate.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.update",
            json!({
                "id": draft_id,
                "policy_type": "general_liability",
                "carrier_name": "Harbor Mutual Insurance",
                "policy_number": "GL-2026-001",
                "effective_date": "2026-04-01",
                "expiration_date": "2027-04-01",
                "annual_premium_cents": 240_000,
                "payment_frequency": "quarterly",
                "minimum_earned_millipercent": 25_000,
                "limits": {
                    "each_occurrence": 100_000_000,
                    "general_aggregate": 200_000_000
                },
                "endorsements": [
                    { "form_number": "CG 20 10 04 13", "description": "Additional Insured", "category": "ai" },
                    { "form_number": "CG 24 04 05 09", "description": "Waiver of Subrogation" }
                ]
            }),
        )
        .await,
    );
    assert_eq!(updated["company_policy"]["additional_insured"], true);
    assert_eq!(updated["company_policy"]["waiver_of_subrogation"], true);
    assert_eq!(updated["company_policy"]["premium_per_period_cents"], 60_000);

    // No-op update is refused as no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.update",
                json!({ "id": draft_id, "carrier_name": "Harbor Mutual Insurance" })
            )
            .await
        ),
        "no_change"
    );

    let activated = TestApp::ok(
        app.run(&owner, c, "insurance_policy.activate", json!({ "id": draft_id }))
            .await,
    );
    assert_eq!(activated["company_policy"]["status"], "active");

    // Active policies cannot be activated again or deleted, but CAN be edited.
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.activate", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_activatable"
    );
    assert_eq!(
        code(
            app.confirm(&owner, c, "insurance_policy.delete", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_deletable"
    );
    let edited_active = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.update",
            json!({ "id": draft_id, "broker_name": "Alex Broker" }),
        )
        .await,
    );
    assert_eq!(edited_active["company_policy"]["broker_name"], "Alex Broker");

    // Duplicate policy_number within the same company is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.create",
                json!({ "policy_number": "GL-2026-001" })
            )
            .await
        ),
        "duplicate_policy_number"
    );

    // 2. Renew from active -> creates pre-filled draft with -R2027 appended, marks prior expired.
    let renewed = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.renew",
            json!({ "id": draft_id, "annual_premium_cents": 260_000 }),
        )
        .await,
    );
    let renewed_id = renewed["company_policy"]["id"].as_str().unwrap().to_owned();
    assert_eq!(renewed["company_policy"]["status"], "draft");
    assert_eq!(renewed["company_policy"]["policy_number"], "GL-2026-001-R2027");
    assert_eq!(renewed["company_policy"]["prior_policy_number"], "GL-2026-001");
    assert_eq!(renewed["company_policy"]["effective_date"], "2027-04-01");
    assert_eq!(renewed["company_policy"]["expiration_date"], "2028-04-01");
    assert_eq!(renewed["company_policy"]["annual_premium_cents"], 260_000);
    assert_eq!(renewed["company_policy"]["carrier_name"], "Harbor Mutual Insurance");
    assert_eq!(renewed["prior_policy"]["status"], "expired");

    // Expired prior policy cannot be edited, deleted, or cancelled, but CAN be renewed again.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.update",
                json!({ "id": draft_id, "notes": "too late" })
            )
            .await
        ),
        "policy_not_editable"
    );
    assert_eq!(
        code(
            app.confirm(&owner, c, "insurance_policy.delete", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_deletable"
    );
    assert_eq!(
        code(
            app.confirm(&owner, c, "insurance_policy.cancel", json!({ "id": draft_id }))
                .await
        ),
        "policy_not_cancellable"
    );
    let renewed_again = TestApp::ok(
        app.run(&owner, c, "insurance_policy.renew", json!({ "id": draft_id }))
            .await,
    );
    assert_eq!(renewed_again["company_policy"]["policy_number"], "GL-2026-001-R2027-2");

    // 3. Activate renewed draft, then cancel with reason -> notes updated; cancelled is terminal.
    TestApp::ok(
        app.run(&owner, c, "insurance_policy.activate", json!({ "id": renewed_id }))
            .await,
    );
    let cancelled = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "insurance_policy.cancel",
            json!({ "id": renewed_id, "reason": "Switched carrier" }),
        )
        .await,
    );
    assert_eq!(cancelled["company_policy"]["status"], "cancelled");
    assert_eq!(cancelled["company_policy"]["notes"], "Cancelled: Switched carrier");

    // Cancelled cannot be edited, deleted, activated, cancelled, or renewed.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.update",
                json!({ "id": renewed_id, "notes": "nope" })
            )
            .await
        ),
        "policy_not_editable"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "insurance_policy.renew", json!({ "id": renewed_id }))
                .await
        ),
        "policy_not_renewable"
    );
    assert_eq!(
        code(
            app.confirm(&owner, c, "insurance_policy.cancel", json!({ "id": renewed_id }))
                .await
        ),
        "policy_not_cancellable"
    );
}

#[tokio::test]
async fn pdf_import_and_documents_dedup_download_and_cleanup() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Import PDF creates a draft with blanks (no placeholder values) + attached full_policy document.
    // Ported from spec/requests/api/books/company_policies_import_spec.rb (extraction is SEAM(#105)).
    let imported = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.import",
            json!({
                "filename": "policy.pdf",
                "content_type": "application/pdf",
                "content_base64": sample_pdf_b64("import-1"),
                "label": "Initial binder"
            }),
        )
        .await,
    );
    let policy_id = imported["company_policy"]["id"].as_str().unwrap().to_owned();
    let doc_id = imported["document"]["id"].as_str().unwrap().to_owned();
    assert_eq!(imported["company_policy"]["status"], "draft");
    assert!(imported["company_policy"]["policy_number"].is_null());
    assert!(imported["company_policy"]["carrier_name"].is_null());
    assert_eq!(imported["document"]["kind"], "full_policy");
    assert_eq!(imported["document"]["filename"], "policy.pdf");
    assert_eq!(imported["extraction_pending"], true);

    // Import refuses non-PDF or spoofed magic bytes.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.import",
                json!({
                    "filename": "pic.png",
                    "content_type": "image/png",
                    "content_base64": sample_png_b64()
                })
            )
            .await
        ),
        "unsupported_file_type"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.import",
                json!({
                    "filename": "fake.pdf",
                    "content_type": "application/pdf",
                    "content_base64": BASE64_STANDARD.encode(b"<html>not a pdf</html>")
                })
            )
            .await
        ),
        "unsupported_file_type"
    );

    // Uploading the exact same file to the SAME policy is refused by SHA-256.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "insurance_policy.document_upload",
                json!({
                    "company_policy_id": policy_id,
                    "filename": "policy-copy.pdf",
                    "content_type": "application/pdf",
                    "content_base64": sample_pdf_b64("import-1"),
                    "kind": "declaration_page"
                })
            )
            .await
        ),
        "duplicate_document"
    );

    // Uploading a PNG endorsement succeeds on the same policy.
    let png_doc = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_upload",
            json!({
                "company_policy_id": policy_id,
                "filename": "endorsement.png",
                "content_type": "image/png",
                "content_base64": sample_png_b64(),
                "kind": "endorsement"
            }),
        )
        .await,
    );
    let png_doc_id = png_doc["document"]["id"].as_str().unwrap().to_owned();

    // Uploading the same PDF to a DIFFERENT policy succeeds (SHA-256 is unique per policy).
    let other_policy = TestApp::ok(app.run(&owner, c, "insurance_policy.create", empty()).await);
    let other_policy_id = other_policy["company_policy"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_upload",
            json!({
                "company_policy_id": other_policy_id,
                "filename": "shared.pdf",
                "content_type": "application/pdf",
                "content_base64": sample_pdf_b64("import-1"),
                "kind": "certificate_of_insurance"
            }),
        )
        .await,
    );

    // List & download documents.
    let listed = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_list",
            json!({ "company_policy_id": policy_id }),
        )
        .await,
    );
    assert_eq!(listed["documents"].as_array().unwrap().len(), 2);

    let dl = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_download",
            json!({ "company_policy_id": policy_id, "id": doc_id }),
        )
        .await,
    );
    let url = dl["download_url"].as_str().unwrap().to_owned();
    let res = visibooks_server::router(app.state.clone())
        .oneshot(Request::get(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get(header::CONTENT_TYPE).unwrap(), "application/pdf");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        body.as_ref(),
        BASE64_STANDARD.decode(sample_pdf_b64("import-1")).unwrap().as_slice()
    );

    // Previewing delete leaves the blob and row intact.
    TestApp::ok(
        app.preview(
            &owner,
            c,
            "insurance_policy.document_delete",
            json!({ "company_policy_id": policy_id, "id": png_doc_id }),
        )
        .await,
    );
    let still_two = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_list",
            json!({ "company_policy_id": policy_id }),
        )
        .await,
    );
    assert_eq!(still_two["documents"].as_array().unwrap().len(), 2);

    // Delete one document (Confirmed, person_only) and verify list shrinks.
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "insurance_policy.document_delete",
            json!({ "company_policy_id": policy_id, "id": png_doc_id }),
        )
        .await,
    );
    let after_del = TestApp::ok(
        app.run(
            &owner,
            c,
            "insurance_policy.document_list",
            json!({ "company_policy_id": policy_id }),
        )
        .await,
    );
    assert_eq!(after_del["documents"].as_array().unwrap().len(), 1);

    // Deleting the draft policy cleans up its remaining document blob too.
    TestApp::ok(
        app.confirm(&owner, c, "insurance_policy.delete", json!({ "id": policy_id }))
            .await,
    );
    let after_policy_del = visibooks_server::router(app.state.clone())
        .oneshot(Request::get(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(after_policy_del.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn charge_tracking_creates_updates_applies_rules_and_reports_installments() {
    // Ported from spec/requests/api/books/company_policy_charge_tracking_spec.rb (company-feed paths).
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 25, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let other_company = app.company(&owner).await;
    let foreign_expense = create_account(
        &app,
        &owner,
        other_company,
        json!({ "number": "6600", "name": "Foreign Insurance", "account_type": "expense" }),
    )
    .await;

    let insurance = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "6600", "name": "Insurance", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let checking_a = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1010", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let card_b = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "2100", "name": "Company Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;

    let (conn_a, feed_a) = setup_csv_feed(&app, &owner, company, checking_a, "Feed A").await;
    let (conn_b, feed_b) = setup_csv_feed(&app, &owner, company, card_b, "Feed B").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "insurance_policy.create",
            json!({
                "policy_type": "professional_liability",
                "status": "active",
                "carrier_name": "Northstar Indemnity Co",
                "policy_number": "PL-9001-00",
                "effective_date": "2026-05-06",
                "expiration_date": "2027-05-06",
                "annual_premium_cents": 89_200,
                "payment_frequency": "monthly"
            }),
        )
        .await,
    );
    let policy_id = created["company_policy"]["id"].as_str().unwrap().to_owned();

    // 1. Installments are off until a charge_pattern is set.
    let off = TestApp::ok(
        app.run(
            &owner,
            company,
            "insurance_policy.installments",
            json!({ "id": policy_id }),
        )
        .await,
    );
    assert_eq!(off["charge_tracking"], json!({ "tracking": false }));

    // 2. Refuses foreign company's expense account and too-short pattern.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "insurance_policy.track_charges",
                json!({
                    "id": policy_id,
                    "charge_pattern": "NORTHSTAR INS",
                    "expense_account_id": foreign_expense
                })
            )
            .await
        ),
        "account_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "insurance_policy.track_charges",
                json!({
                    "id": policy_id,
                    "charge_pattern": "NS",
                    "expense_account_id": insurance
                })
            )
            .await
        ),
        "charge_pattern_too_short"
    );
    let check_unchanged = TestApp::ok(
        app.run(&owner, company, "insurance_policy.get", json!({ "id": policy_id }))
            .await,
    );
    assert!(check_unchanged["company_policy"]["charge_pattern"].is_null());

    // 3. Seed company-feed charges across two feeds, including a duplicate within 3 days,
    // an ignored copy, an unrelated merchant, and a charge 5 days before effective_date (included by 7-day early window).
    let now = app.now();
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-1",
        "2026-05-06",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    insert_txn(
        &app,
        company,
        conn_a,
        feed_a,
        "ext-2",
        "2026-05-07",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await; // duplicate copy on other feed
    let ignored_id = insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-3",
        "2026-05-27",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    TestApp::ok(
        app.run(&owner, company, "bank_transaction.ignore", json!({ "id": ignored_id }))
            .await,
    );
    insert_txn(
        &app,
        company,
        conn_a,
        feed_a,
        "ext-4",
        "2026-05-27",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-5",
        "2026-06-27",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-6",
        "2026-07-27",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-7",
        "2026-08-27",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-other",
        "2026-07-01",
        -7434,
        Some("OFFICE SUPPLY CO"),
        now,
    )
    .await;
    // Out-of-window charge (10 days before effective -> excluded because early window is 7 days).
    insert_txn(
        &app,
        company,
        conn_b,
        feed_b,
        "ext-early",
        "2026-04-26",
        -7434,
        Some("NORTHSTAR INS PRO L"),
        now,
    )
    .await;

    // 4. With create_rules: false (desktop assistant / agent path): saves pattern & account, creates 0 rules.
    let (agent, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    // Agent cannot create rules directly (create_rules defaults to true -> person_only).
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "insurance_policy.track_charges",
                json!({
                    "id": policy_id,
                    "charge_pattern": "NORTHSTAR INS",
                    "expense_account_id": insurance
                })
            )
            .await
        ),
        "person_only"
    );

    // Agent CAN save pattern & account with create_rules: false!
    let saved_only = TestApp::ok(
        app.run(
            &agent,
            company,
            "insurance_policy.track_charges",
            json!({
                "id": policy_id,
                "charge_pattern": "NORTHSTAR INS",
                "expense_account_id": insurance,
                "create_rules": false,
                "apply_now": true
            }),
        )
        .await,
    );
    assert_eq!(saved_only["applied"]["company"], 0);
    assert!(saved_only["company_policy"]["company_rule"].is_null());
    let rules_after_false = TestApp::ok(app.run(&owner, company, "rule.list", empty()).await);
    assert_eq!(rules_after_false["rules"].as_array().unwrap().len(), 0);

    // Check installment tracking report right after setting charge_pattern.
    let tracking = &saved_only["company_policy"]["charge_tracking"];
    assert_eq!(tracking["tracking"], true);
    assert_eq!(tracking["installments_paid"], 5);
    assert_eq!(tracking["installments_expected"], 12);
    assert_eq!(tracking["installments_missed"], 0);
    assert_eq!(tracking["paid_cents"], 5 * 7434);
    assert_eq!(tracking["status"], "on_track");
    assert_eq!(tracking["next_expected_on"], "2026-09-27");
    assert_eq!(tracking["in_company_inbox_count"], 5);
    let payments = tracking["payments"].as_array().unwrap();
    assert_eq!(payments.len(), 6); // 5 counted + 1 duplicate
    assert_eq!(payments.iter().filter(|p| !p["duplicate_of"].is_null()).count(), 1);
    assert!(payments.iter().all(|p| p["amount_matches"] == true));

    // Policy list shows compact charge_tracking summary.
    let listed = TestApp::ok(app.run(&owner, company, "insurance_policy.list", empty()).await);
    let row = &listed["company_policies"][0];
    assert_eq!(row["charge_pattern"], "NORTHSTAR INS");
    assert_eq!(row["charge_tracking"]["installments_paid"], 5);
    assert_eq!(row["charge_tracking"]["status"], "on_track");
    assert_eq!(listed["summary"]["active_count"], 1);
    assert_eq!(listed["summary"]["total_annual_premium_cents"], 89_200);

    // Move clock forward past grace period -> reports missed installments (behind).
    app.set_now(Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap());
    let behind = TestApp::ok(
        app.run(
            &owner,
            company,
            "insurance_policy.installments",
            json!({ "id": policy_id }),
        )
        .await,
    );
    assert_eq!(behind["charge_tracking"]["status"], "behind");
    assert_eq!(behind["charge_tracking"]["installments_missed"], 2); // Sep 27 and Oct 27 (Nov 27 still within 10-day grace)
    assert_eq!(behind["charge_tracking"]["next_expected_on"], "2026-11-27");
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 25, 12, 0, 0).unwrap());

    // 5. Person approves/creates a matching active rule separately -> policy.get links it via LinkedRules!
    let approved_rule = TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Northstar Insurance Approved",
                "description_pattern": "northstar ins",
                "rule_action": "categorize",
                "category_account_id": insurance,
                "active": true,
                "auto_apply": true
            }),
        )
        .await,
    );
    let approved_rule_id = approved_rule["rule"]["id"].as_str().unwrap().to_owned();
    let linked = TestApp::ok(
        app.run(&owner, company, "insurance_policy.get", json!({ "id": policy_id }))
            .await,
    );
    assert_eq!(linked["company_policy"]["company_rule"]["id"], approved_rule_id);

    // 6. Now run track_charges with create_rules: true and apply_now: true -> creates policy's own
    // categorize rule through rule.* and applies it to waiting bank rows.
    let tracked = TestApp::ok(
        app.run(
            &owner,
            company,
            "insurance_policy.track_charges",
            json!({
                "id": policy_id,
                "charge_pattern": "NORTHSTAR INS",
                "expense_account_id": insurance,
                "create_rules": true,
                "apply_now": true
            }),
        )
        .await,
    );
    let own_rule_id = tracked["company_policy"]["company_rule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(own_rule_id, approved_rule_id);
    assert_eq!(tracked["company_policy"]["company_rule"]["auto_apply"], true);
    assert_eq!(tracked["company_policy"]["company_rule"]["rule_action"], "categorize");
    // All 7 non-ignored matching pending rows (including ext-early + ext-2) categorized via rule::apply_rule_in_tx.
    assert_eq!(tracked["applied"]["company"], 7);
    assert_eq!(tracked["applied"]["failures"].as_array().unwrap().len(), 0);
    // In-window payments are now "recorded" (not in_company_inbox).
    assert_eq!(
        tracked["company_policy"]["charge_tracking"]["in_company_inbox_count"],
        0
    );
    assert!(
        tracked["company_policy"]["charge_tracking"]["payments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["state"] == "recorded")
    );

    // 7. Running track_charges again with a refined pattern updates the SAME rule (no extra rule created).
    let rules_before = TestApp::ok(app.run(&owner, company, "rule.list", empty()).await)["rules"]
        .as_array()
        .unwrap()
        .len();
    let updated_track = TestApp::ok(
        app.run(
            &owner,
            company,
            "insurance_policy.track_charges",
            json!({
                "id": policy_id,
                "charge_pattern": "NORTHSTAR INS PRO",
                "expense_account_id": insurance
            }),
        )
        .await,
    );
    assert_eq!(updated_track["company_policy"]["company_rule"]["id"], own_rule_id);
    let rules_after = TestApp::ok(app.run(&owner, company, "rule.list", empty()).await)["rules"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(rules_before, rules_after);

    // Verify rule versions recorded via rule.* (v1 + v2).
    let rule_detail = TestApp::ok(app.run(&owner, company, "rule.get", json!({ "id": own_rule_id })).await);
    assert_eq!(rule_detail["rule"]["description_pattern"], "NORTHSTAR INS PRO");
    assert_eq!(rule_detail["versions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rls_and_role_permissions_are_enforced() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;
    app.grant(co_a, &viewer, Role::Viewer).await;

    let pol = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "insurance_policy.create",
            json!({ "carrier_name": "Cedar Casualty" }),
        )
        .await,
    );
    let pol_id = pol["company_policy"]["id"].as_str().unwrap().to_owned();

    // Viewer can read, cannot write.
    TestApp::ok(app.run(&viewer, co_a, "insurance_policy.list", empty()).await);
    TestApp::ok(
        app.run(&viewer, co_a, "insurance_policy.get", json!({ "id": pol_id }))
            .await,
    );
    assert_eq!(
        code(app.run(&viewer, co_a, "insurance_policy.create", empty()).await),
        "forbidden"
    );

    // RLS hides company A's policy from company B.
    let list_b = TestApp::ok(app.run(&owner, co_b, "insurance_policy.list", empty()).await);
    assert_eq!(list_b["company_policies"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(
            app.run(&owner, co_b, "insurance_policy.get", json!({ "id": pol_id }))
                .await
        ),
        "not_found"
    );
}

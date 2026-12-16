mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

fn b64(s: &str) -> String {
    BASE64.encode(s.as_bytes())
}

async fn create_account(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    number: &str,
    name: &str,
    account_type: &str,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({
                "number": number,
                "name": name,
                "account_type": account_type,
            }),
        )
        .await,
    );
    Uuid::parse_str(res["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_company_with_accounts(app: &TestApp) -> (visibooks_server::Actor, Uuid, Uuid, Uuid, Uuid) {
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2000-01-01").await;
    let cash = create_account(app, &owner, company, "1000", "Cash", "asset").await;
    let rev = create_account(app, &owner, company, "4000", "Revenue", "revenue").await;
    let exp = create_account(app, &owner, company, "5000", "Office Supplies", "expense").await;
    (owner, company, cash, rev, exp)
}

#[tokio::test]
async fn preview_and_confirm_creates_drafts_auto_creates_periods_and_records_provenance() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, cash_id, rev_id, _) = setup_company_with_accounts(&app).await;

    // Pre-create January 2026 so preview reports one existing period and one to create.
    let jan_period = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({
                "name": "January 2026",
                "start_date": "2026-01-01",
                "end_date": "2026-01-31",
            }),
        )
        .await,
    );
    let jan_period_id = jan_period["period"]["id"].as_str().unwrap().to_owned();

    // Uses column aliases, $, commas, exact number + case-insensitive name, entry_memo & shared memo fallback.
    let csv = "\u{feff}je_id,txn_date,acct_no,dr,cr,description,entry_description\n\
               E1,2026-01-10,1000,\"$1,250.50\",,Deposit,Client invoice #1\n\
               E1,2026-01-10,revenue,,\"$1,250.50\",Sale,\n\
               E2,2026-02-05,1000,300.00,,Shared memo,\n\
               E2,2026-02-05,office supplies,,300.00,Shared memo,\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({
                "filename": "jan-feb.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );

    let upload_id = prev["csv_upload_id"].as_str().unwrap().to_owned();
    assert_eq!(prev["csv_upload"]["status"], "pending");
    assert_eq!(prev["csv_upload"]["filename"], "jan-feb.csv");
    assert_eq!(prev["csv_upload"]["row_count"], 4);
    assert_eq!(prev["grouping_mode"], "entry_id");
    assert_eq!(prev["delimiter"], ",");
    assert_eq!(prev["total_valid"], 2);
    assert_eq!(prev["total_invalid"], 0);
    assert_eq!(prev["entries"][0]["memo"], "Client invoice #1");
    assert_eq!(prev["entries"][0]["lines"][0]["account_id"], cash_id.to_string());
    assert_eq!(prev["entries"][0]["lines"][1]["account_id"], rev_id.to_string());
    assert_eq!(prev["entries"][1]["memo"], "Shared memo");

    // Period analysis: Jan exists, Feb will be created.
    assert_eq!(prev["periods_existing"].as_array().unwrap().len(), 1);
    assert_eq!(prev["periods_existing"][0]["id"], jan_period_id);
    assert_eq!(prev["periods_to_create"].as_array().unwrap().len(), 1);
    assert_eq!(prev["periods_to_create"][0]["name"], "February 2026");

    // Confirm both (with duplicate index 0 to verify deduplication).
    let conf = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.confirm",
            json!({
                "id": upload_id,
                "entry_indices": [0, 0, 1],
            }),
        )
        .await,
    );

    assert_eq!(conf["already_imported"], false);
    assert_eq!(conf["imported_count"], 2);
    assert_eq!(conf["skipped_count"], 0);
    assert_eq!(conf["csv_upload"]["status"], "imported");
    let created = conf["journal_entries"].as_array().unwrap();
    assert_eq!(created.len(), 2);
    assert_eq!(created[0]["status"], "draft");
    assert_eq!(created[0]["source"], "import");
    assert_eq!(created[0]["csv_upload_id"], upload_id);
    assert_eq!(created[0]["period_id"], jan_period_id);
    assert_eq!(created[1]["status"], "draft");
    assert_eq!(created[1]["source"], "import");

    // Journal detail provenance includes the uploaded CSV filename and timestamp.
    let entry_id = created[0]["id"].as_str().unwrap();
    let detail = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": entry_id })).await);
    assert_eq!(detail["journal_entry"]["csv_upload_id"], upload_id);
    assert_eq!(detail["journal_entry"]["provenance"]["csv_upload_id"], upload_id);
    assert_eq!(detail["journal_entry"]["provenance"]["csv_filename"], "jan-feb.csv");
    assert!(detail["journal_entry"]["provenance"]["csv_uploaded_at"].is_string());

    // Person can post the imported draft.
    let posted = TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": entry_id }))
            .await,
    );
    assert_eq!(posted["journal_entry"]["status"], "posted");

    // List and get reflect imported status and linked entries.
    let listed = TestApp::ok(
        app.run(&owner, company, "csv_import.list", json!({ "status": "imported" }))
            .await,
    );
    assert_eq!(listed["csv_uploads"].as_array().unwrap().len(), 1);
    assert_eq!(listed["csv_uploads"][0]["id"], upload_id);

    let fetched = TestApp::ok(
        app.run(&owner, company, "csv_import.get", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(fetched["csv_upload"]["imported_count"], 2);
    assert_eq!(fetched["journal_entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn confirm_is_idempotent_refuses_client_lines_and_rederives_from_stored_file() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, exp_id) = setup_company_with_accounts(&app).await;

    // Entry 0 uses 1000 & 5000 (valid now); Entry 1 uses 1000 & 6000 (missing now!).
    let csv = "entry_id,date,account,debit,credit\n\
               1,2026-01-10,1000,100.00,\n\
               1,2026-01-10,5000,,100.00\n\
               2,2026-01-11,1000,250.00,\n\
               2,2026-01-11,6000,,250.00\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({
                "filename": "rederive.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    let upload_id = prev["csv_upload_id"].as_str().unwrap().to_owned();
    assert_eq!(prev["total_valid"], 1);
    assert_eq!(prev["total_invalid"], 1);

    // Client-sent grouped_entries must be refused (deny_unknown_fields).
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.confirm",
                json!({
                    "id": upload_id,
                    "entry_indices": [0],
                    "grouped_entries": [],
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Between preview and confirm: deactivate 5000 (making Entry 0 invalid)
    // and create 6000 (making Entry 1 valid). Confirm re-derives from the stored file!
    TestApp::ok(
        app.run(&owner, company, "account.deactivate", json!({ "id": exp_id }))
            .await,
    );
    create_account(&app, &owner, company, "6000", "Utilities", "expense").await;

    let conf1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.confirm",
            json!({
                "id": upload_id,
                "entry_indices": [0, 1],
            }),
        )
        .await,
    );
    assert_eq!(conf1["already_imported"], false);
    assert_eq!(conf1["imported_count"], 1);
    assert_eq!(conf1["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(conf1["journal_entries"][0]["entry_date"], "2026-01-11");
    assert_eq!(conf1["journal_entries"][0]["total_debits"], 25_000);

    // Second confirm is idempotent: returns the same entry without creating duplicates.
    let conf2 = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(conf2["already_imported"], true);
    assert_eq!(conf2["imported_count"], 1);
    assert_eq!(conf2["journal_entries"][0]["id"], conf1["journal_entries"][0]["id"]);

    let all_entries = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert_eq!(all_entries["journal_entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_upload_refused_with_earlier_id_and_isolated_by_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company_a, _, _, _) = setup_company_with_accounts(&app).await;
    let company_b = app.company(&owner).await;
    create_account(&app, &owner, company_b, "1000", "Cash", "asset").await;
    create_account(&app, &owner, company_b, "4000", "Revenue", "revenue").await;

    let csv = "date,account,debit,credit\n2026-01-10,1000,50.00,\n2026-01-10,4000,,50.00\n";
    let first = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "csv_import.preview",
            json!({
                "filename": "first.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    let first_id = first["csv_upload_id"].as_str().unwrap();

    // Same content (even with BOM and different filename) in company A is refused with earlier upload id.
    let dup = app
        .run(
            &owner,
            company_a,
            "csv_import.preview",
            json!({
                "filename": "renamed.csv",
                "content_base64": b64(&format!("\u{feff}{csv}")),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(dup.code(), "duplicate_upload");
    assert!(
        dup.to_string().contains(first_id),
        "expected error detail to include earlier upload id {first_id}, got: {dup}"
    );

    // Company B can upload the same CSV (RLS & per-company uniqueness).
    let in_b = TestApp::ok(
        app.run(
            &owner,
            company_b,
            "csv_import.preview",
            json!({
                "filename": "first.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    assert_ne!(in_b["csv_upload_id"], first_id);

    // Company B cannot view or mutate Company A's upload.
    assert_eq!(
        code(
            app.run(&owner, company_b, "csv_import.get", json!({ "id": first_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, company_b, "csv_import.confirm", json!({ "id": first_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, company_b, "csv_import.cancel", json!({ "id": first_id }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn cancel_prevents_confirm_and_imported_cannot_be_cancelled() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    let csv1 = "date,account,debit,credit\n2026-01-10,1000,10.00,\n2026-01-10,4000,,10.00\n";
    let up1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "c1.csv", "content_base64": b64(csv1) }),
        )
        .await,
    );
    let id1 = up1["csv_upload_id"].as_str().unwrap();

    let cancelled = TestApp::ok(
        app.run(&owner, company, "csv_import.cancel", json!({ "id": id1 }))
            .await,
    );
    assert_eq!(cancelled["csv_upload"]["status"], "cancelled");

    // Cancelling again is no_change.
    assert_eq!(
        code(
            app.run(&owner, company, "csv_import.cancel", json!({ "id": id1 }))
                .await
        ),
        "no_change"
    );
    // Confirming a cancelled upload is refused.
    assert_eq!(
        code(
            app.run(&owner, company, "csv_import.confirm", json!({ "id": id1 }))
                .await
        ),
        "upload_cancelled"
    );

    // Imported upload cannot be cancelled.
    let csv2 = "date,account,debit,credit\n2026-01-11,1000,20.00,\n2026-01-11,4000,,20.00\n";
    let up2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "c2.csv", "content_base64": b64(csv2) }),
        )
        .await,
    );
    let id2 = up2["csv_upload_id"].as_str().unwrap();
    TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": id2 }))
            .await,
    );
    assert_eq!(
        code(
            app.run(&owner, company, "csv_import.cancel", json!({ "id": id2 }))
                .await
        ),
        "already_imported"
    );
}

#[tokio::test]
async fn skips_closed_periods_and_enforces_ledger_start_date() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    // Set ledger_start_date = 2026-01-01 directly in company_settings.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query(
            "INSERT INTO company_settings (company_id, ledger_start_date, created_at, updated_at)
             VALUES ($1, '2026-01-01', $2, $2)
             ON CONFLICT (company_id) DO UPDATE SET ledger_start_date = '2026-01-01'",
        )
        .bind(company)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Create and close January 2026; create open February 2026.
    let jan = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );
    let jan_id = jan["period"]["id"].as_str().unwrap();
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": jan_id })).await);

    TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );

    let csv = "entry_id,date,account,debit,credit\n\
               old,2025-12-20,1000,10.00,\n\
               old,2025-12-20,4000,,10.00\n\
               jan,2026-01-15,1000,20.00,\n\
               jan,2026-01-15,4000,,20.00\n\
               feb,2026-02-15,1000,30.00,\n\
               feb,2026-02-15,4000,,30.00\n\
               mar,2026-03-15,1000,40.00,\n\
               mar,2026-03-15,4000,,40.00\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "dates.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    assert_eq!(prev["total_valid"], 3);
    assert_eq!(prev["total_invalid"], 1);
    assert_eq!(
        prev["entries"][0]["errors"][0],
        "Date 2025-12-20 is before ledger start date (2026-01-01)"
    );

    let upload_id = prev["csv_upload_id"].as_str().unwrap();
    let conf = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(conf["imported_count"], 2);
    assert_eq!(conf["skipped_count"], 1); // Jan 2026 skipped because closed

    let dates: Vec<&str> = conf["journal_entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["entry_date"].as_str().unwrap())
        .collect();
    assert_eq!(dates, vec!["2026-02-15", "2026-03-15"]);
}

#[tokio::test]
async fn tsv_sequential_balance_grouping_overrides_and_zero_row_handling() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    // Tab-delimited without entry_id -> defaults to sequential_balance; includes a zero row.
    let tsv = "date\taccount\tdebit\tcredit\tmemo\n\
               2026-01-10\t1000\t100.00\t\tLine 1\n\
               2026-01-10\t5000\t0\t0\tNote row\n\
               2026-01-10\t4000\t\t100.00\tLine 2\n\
               2026-01-11\t1000\t50.00\t\tSecond\n\
               2026-01-11\t4000\t\t50.00\tSecond\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "export.tsv", "content_base64": b64(tsv) }),
        )
        .await,
    );
    assert_eq!(prev["delimiter"], "\t");
    assert_eq!(prev["grouping_mode"], "sequential_balance");
    assert_eq!(prev["total_valid"], 2);
    assert!(
        prev["entries"][0]["warnings"]
            .as_array()
            .unwrap()
            .contains(&Value::String("1 row(s) with zero amounts".into()))
    );

    let upload_id = prev["csv_upload_id"].as_str().unwrap();
    let conf = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(conf["imported_count"], 2);

    // Zero row was omitted when creating journal_lines (Postgres requires amount_cents > 0).
    let first_je_id = conf["journal_entries"][0]["id"].as_str().unwrap();
    let detail = TestApp::ok(
        app.run(&owner, company, "journal.get", json!({ "id": first_je_id }))
            .await,
    );
    assert_eq!(detail["journal_entry"]["lines"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn enforces_file_size_row_limits_and_input_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    // Invalid base64, empty, invalid UTF-8, blank filename.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.preview",
                json!({ "filename": "a.csv", "content_base64": "!!!not-base64!!!" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.preview",
                json!({ "filename": "   ", "content_base64": b64("a,b\n1,2") }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.preview",
                json!({ "filename": "bad.csv", "content_base64": BASE64.encode([0xff, 0xfe]) }),
            )
            .await
        ),
        "invalid_input"
    );

    // Over 10 MB -> file_too_large.
    let big = vec![b'a'; 10 * 1024 * 1024 + 1];
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.preview",
                json!({ "filename": "big.csv", "content_base64": BASE64.encode(&big) }),
            )
            .await
        ),
        "file_too_large"
    );

    // Over 50,000 rows -> too_many_rows.
    let mut many = String::from("d,a,dr,cr\n");
    for _ in 0..50_001 {
        many.push_str("1,2,3,4\n");
    }
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.preview",
                json!({ "filename": "many.csv", "content_base64": b64(&many) }),
            )
            .await
        ),
        "too_many_rows"
    );
}

#[tokio::test]
async fn permissions_viewer_cannot_prepare_agent_can_import_drafts_but_not_post() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;
    let viewer = app.person("Viewer").await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent_read, _) = app.agent(company, &owner, &[Permission::Read]).await;
    let (agent_prep, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    let csv = "date,account,debit,credit\n2026-01-10,1000,75.00,\n2026-01-10,4000,,75.00\n";

    // Viewer cannot preview; read-only agent is denied by mutation policy.
    assert_eq!(
        code(
            app.run(
                &viewer,
                company,
                "csv_import.preview",
                json!({ "filename": "v.csv", "content_base64": b64(csv) }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &agent_read,
                company,
                "csv_import.preview",
                json!({ "filename": "a.csv", "content_base64": b64(csv) }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Prepare-scoped agent can preview and confirm into drafts.
    let prev = TestApp::ok(
        app.run(
            &agent_prep,
            company,
            "csv_import.preview",
            json!({ "filename": "agent.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload_id = prev["csv_upload_id"].as_str().unwrap();

    let conf = TestApp::ok(
        app.run(&agent_prep, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    let entry_id = conf["journal_entries"][0]["id"].as_str().unwrap();

    // Viewer can read list & get.
    TestApp::ok(app.run(&viewer, company, "csv_import.list", empty()).await);
    TestApp::ok(
        app.run(&viewer, company, "csv_import.get", json!({ "id": upload_id }))
            .await,
    );

    // Agent cannot post the imported draft (person_only).
    assert_eq!(
        code(
            app.run(&agent_prep, company, "journal.post", json!({ "id": entry_id }))
                .await
        ),
        "person_only"
    );
}

#[tokio::test]
async fn grouping_mode_overrides_out_of_range_indices_and_preview_rollback() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    // 4 rows on the same date: per_row_pairs -> 2 entries; by_date -> 1 entry.
    let csv = "date,account,debit,credit,memo\n\
               2026-01-10,1000,100.00,,First\n\
               2026-01-10,4000,,100.00,First\n\
               2026-01-10,1000,200.00,,Second\n\
               2026-01-10,4000,,200.00,Second\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({
                "filename": "modes.csv",
                "content_base64": b64(csv),
                "grouping_mode": "per_row_pairs",
            }),
        )
        .await,
    );
    assert_eq!(prev["grouping_mode"], "per_row_pairs");
    assert_eq!(prev["entries"].as_array().unwrap().len(), 2);
    let upload_id = prev["csv_upload_id"].as_str().unwrap();

    // Out-of-range entry_indices is invalid_input.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "csv_import.confirm",
                json!({
                    "id": upload_id,
                    "entry_indices": [0, 5],
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Confirm in preview mode rolls back cleanly and keeps upload pending.
    let dry = TestApp::ok(
        app.preview(
            &owner,
            company,
            "csv_import.confirm",
            json!({
                "id": upload_id,
                "grouping_mode": "by_date",
            }),
        )
        .await,
    );
    assert_eq!(dry["preview"], true);
    assert_eq!(dry["imported_count"], 1);
    let still_pending = TestApp::ok(
        app.run(&owner, company, "csv_import.get", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(still_pending["csv_upload"]["status"], "pending");
    assert!(still_pending["journal_entries"].as_array().unwrap().is_empty());

    // Actual commit with by_date override merges all 4 rows into 1 balanced draft.
    let committed = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.confirm",
            json!({
                "id": upload_id,
                "grouping_mode": "by_date",
            }),
        )
        .await,
    );
    assert_eq!(committed["imported_count"], 1);
    assert_eq!(committed["csv_upload"]["grouping_mode"], "by_date");
    assert_eq!(committed["journal_entries"][0]["total_debits"], 30_000);
}

#[tokio::test]
async fn date_warnings_use_command_clock_and_posted_csv_upload_id_is_immutable() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;
    app.set_now(
        chrono::DateTime::parse_from_rfc3339("2026-06-15T12:00:00Z")
            .unwrap()
            .to_utc(),
    );

    let csv = "entry_id,date,account,debit,credit\n\
               old,2024-05-01,1000,10.00,\n\
               old,2024-05-01,4000,,10.00\n\
               fut,2026-07-01,1000,20.00,\n\
               fut,2026-07-01,4000,,20.00\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({
                "filename": "clock.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    assert!(
        prev["entries"][0]["warnings"]
            .as_array()
            .unwrap()
            .contains(&Value::String("Date is more than 1 year in the past".into()))
    );
    assert!(
        prev["entries"][1]["warnings"]
            .as_array()
            .unwrap()
            .contains(&Value::String("Date is in the future".into()))
    );

    let upload_id = prev["csv_upload_id"].as_str().unwrap();
    let conf = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.confirm",
            json!({ "id": upload_id, "entry_indices": [0] }),
        )
        .await,
    );
    let entry_id = Uuid::parse_str(conf["journal_entries"][0]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": entry_id }))
            .await,
    );

    // Direct SQL attempt to clear csv_upload_id on a posted entry is blocked by trigger.
    let mut tx = app.store.begin(company).await.unwrap();
    let err = sqlx::query("UPDATE journal_entries SET csv_upload_id = NULL WHERE id = $1")
        .bind(entry_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("immutable"),
        "expected immutability trigger error, got: {err}"
    );
}

#[tokio::test]
async fn stores_new_uploads_in_blob_store_skips_in_preview_and_reads_legacy_raw_csv() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, _, _, _) = setup_company_with_accounts(&app).await;

    let csv = "entry_id,date,account,debit,credit,memo\n\
               1,2026-01-10,1000,125.00,,Blob deposit\n\
               1,2026-01-10,4000,,125.00,Blob deposit\n";

    // 1. Command preview mode (Mode::Preview) rolls back DB AND skips writing to BlobStore.
    let dry = TestApp::ok(
        app.preview(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "dry.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    assert_eq!(dry["preview"], true);
    let dry_id = Uuid::parse_str(dry["csv_upload_id"].as_str().unwrap()).unwrap();
    let dry_key = visibooks_domain::csv_import::blob_key(company, dry_id);
    assert!(
        app.state.blobs.get(&dry_key).await.unwrap().is_none(),
        "preview mode must not write a blob"
    );

    // 2. Commit writes raw CSV to BlobStore keyed by upload id, sets blob_key, and leaves raw_csv NULL.
    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({ "filename": "blob.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(prev["csv_upload_id"].as_str().unwrap()).unwrap();
    let expected_key = visibooks_domain::csv_import::blob_key(company, upload_id);

    let mut tx = app.store.begin(company).await.unwrap();
    let loaded = visibooks_store::csv_uploads::get_for_update_with_data(&mut tx, upload_id)
        .await
        .unwrap()
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(loaded.upload.blob_key.as_deref(), Some(expected_key.as_str()));
    assert!(loaded.raw_csv.is_none(), "new uploads must not populate raw_csv bytea");
    assert_eq!(
        app.state.blobs.get(&expected_key).await.unwrap().as_deref(),
        Some(csv.as_bytes())
    );

    // Confirm reads the CSV back from BlobStore and creates the draft entry.
    let conf = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    assert_eq!(conf["imported_count"], 1);
    assert_eq!(conf["journal_entries"][0]["total_debits"], 12_500);

    // 3. Legacy row with raw_csv populated and blob_key IS NULL still confirms cleanly.
    let legacy_csv = "entry_id,date,account,debit,credit,memo\n\
                      L1,2026-01-12,1000,88.00,,Legacy bytea\n\
                      L1,2026-01-12,4000,,88.00,Legacy bytea\n";
    let legacy_id = visibooks_store::new_id();
    let mut tx = app.store.begin(company).await.unwrap();
    visibooks_store::csv_uploads::create(
        &mut tx,
        company,
        visibooks_store::csv_uploads::NewCsvUpload {
            id: legacy_id,
            created_by: None,
            filename: "legacy.csv",
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            byte_size: legacy_csv.len() as i64,
            blob_key: None,
            raw_csv: Some(legacy_csv.as_bytes()),
            row_count: 2,
            entry_count: 1,
            column_mapping: &json!({}),
            grouping_mode: visibooks_domain::csv_import::GroupingMode::EntryId,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let legacy_conf = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": legacy_id }))
            .await,
    );
    assert_eq!(legacy_conf["imported_count"], 1);
    assert_eq!(legacy_conf["journal_entries"][0]["total_debits"], 8_800);

    // 4. Row with neither blob_key nor raw_csv (e.g. Rails-imported metadata row) returns csv_file_missing.
    let empty_id = visibooks_store::new_id();
    let mut tx = app.store.begin(company).await.unwrap();
    visibooks_store::csv_uploads::create(
        &mut tx,
        company,
        visibooks_store::csv_uploads::NewCsvUpload {
            id: empty_id,
            created_by: None,
            filename: "rails-imported.csv",
            sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            byte_size: 0,
            blob_key: None,
            raw_csv: None,
            row_count: 2,
            entry_count: 1,
            column_mapping: &json!({}),
            grouping_mode: visibooks_domain::csv_import::GroupingMode::EntryId,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        code(
            app.run(&owner, company, "csv_import.confirm", json!({ "id": empty_id }))
                .await
        ),
        "csv_file_missing"
    );
}

#[tokio::test]
async fn csv_imported_entry_refuses_linked_adjustment_and_does_not_burn_idempotency_key() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let (owner, company, cash_id, rev_id, _) = setup_company_with_accounts(&app).await;

    let jan = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({
                "name": "January 2026",
                "start_date": "2026-01-01",
                "end_date": "2026-01-31",
            }),
        )
        .await,
    )["period"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let csv = "date,account,debit,credit,memo\n\
               2026-01-12,1000,75.00,,CSV deposit\n\
               2026-01-12,4000,,75.00,CSV deposit\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "csv_import.preview",
            json!({
                "filename": "jan-csv.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    let upload_id = prev["csv_upload_id"].as_str().unwrap().to_owned();
    let conf = TestApp::ok(
        app.run(&owner, company, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    let csv_entry_id = conf["journal_entries"][0]["id"].as_str().unwrap().to_owned();

    // Draft CSV-imported entry has source = "import", csv_upload_id set, and is not eligible.
    let draft_detail = TestApp::ok(
        app.run(&owner, company, "journal.get", json!({ "id": csv_entry_id }))
            .await,
    )["journal_entry"]
        .clone();
    assert_eq!(draft_detail["source"], "import");
    assert_eq!(draft_detail["csv_upload_id"], upload_id);
    assert_eq!(draft_detail["provenance"]["csv_upload_id"], upload_id);
    assert_eq!(draft_detail["can_create_adjustment"], false);
    assert_eq!(draft_detail["adjustment_unavailable_reason"], "entry_not_posted");

    // Once posted, CSV provenance remains and linked adjustments are refused with `source_workflow_entry`.
    let posted = TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": csv_entry_id }))
            .await,
    )["journal_entry"]
        .clone();
    assert_eq!(posted["source"], "import");
    assert_eq!(posted["csv_upload_id"], upload_id);
    assert_eq!(posted["can_create_adjustment"], false);
    assert_eq!(posted["adjustment_unavailable_reason"], "source_workflow_entry");

    let req = json!({
        "id": csv_entry_id,
        "period_id": jan,
        "entry_date": "2026-01-20",
        "reason": "Correct imported amount",
        "idempotency_key": "csv-adj-key-1",
    });

    // Both preview and commit refuse with `source_workflow_entry`.
    assert_eq!(
        code(
            app.preview(&owner, company, "journal.create_adjustment", req.clone())
                .await
        ),
        "source_workflow_entry"
    );
    let err = app
        .run(&owner, company, "journal.create_adjustment", req)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "source_workflow_entry");
    assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);

    // The failed request did not burn the idempotency key: a manual posted entry can use it.
    let manual_draft = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "period_id": jan,
                "entry_date": "2026-01-14",
                "memo": "Manual sale",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 5_000 },
                    { "account_id": rev_id, "side": "credit", "amount": 5_000 },
                ]
            }),
        )
        .await,
    )["journal_entry"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": manual_draft }))
            .await,
    );

    let adj = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create_adjustment",
            json!({
                "id": manual_draft,
                "period_id": jan,
                "entry_date": "2026-01-20",
                "reason": "Correct manual amount",
                "idempotency_key": "csv-adj-key-1",
            }),
        )
        .await,
    );
    assert_eq!(adj["journal_entry"]["adjusts_entry_id"], manual_draft);
}

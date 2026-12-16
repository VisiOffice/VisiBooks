mod common;

use std::collections::HashMap;
use std::io::{Cursor, Read as _};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::ledger::{self, EntryStatus, EntryType, PostedLine, Side, TrialBalanceAccount};
use visibooks_domain::ledger_export::{
    self, ExportLimits, ExportManifest, FORMAT_NAME, FORMAT_VERSION, parse_csv, unescape_csv_text,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::ledger_exports::{self as store_exports, SnapshotLoadError};
use zip::ZipArchive;

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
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

fn unzip_all(zip_bytes: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).expect("valid ZIP archive");
    let mut out = HashMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("zip entry");
        let name = entry.name().expect("zip entry name").into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).expect("read zip entry");
        out.insert(name, buf);
    }
    out
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, payload: Value) -> Uuid {
    let res = TestApp::ok(app.run(actor, company, "account.create", payload).await);
    Uuid::parse_str(res["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_and_post(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    date: &str,
    memo: Option<&str>,
    lines: Value,
) -> Uuid {
    let mut input = json!({
        "entry_date": date,
        "lines": lines,
    });
    if let Some(m) = memo {
        input["memo"] = json!(m);
    }
    let created = TestApp::ok(app.run(actor, company, "journal.create", input).await);
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
}

#[tokio::test]
async fn archive_round_trip_verifies_manifest_csvs_escaping_and_matches_live_reports() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
    app.set_now(now);

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    // Leading-zero account number + formula-injection account name.
    let cash_id = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "0010",
            "name": "=UNTRUSTED()",
            "account_type": "asset",
            "sub_type": "cash"
        }),
    )
    .await;
    let rev_id = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "4000",
            "name": "Sales Revenue",
            "account_type": "revenue",
            "sub_type": "income"
        }),
    )
    .await;
    // Child zero-activity account (must appear in accounts.csv and general_ledger_balances.csv).
    let child_rev_id = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "4010",
            "name": "Other Income",
            "account_type": "revenue",
            "sub_type": "other_income",
            "parent_id": rev_id
        }),
    )
    .await;
    // Account that has activity, nets to zero via reversal, and is deactivated before export.
    let legacy_exp_id = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "5000",
            "name": "Legacy Expense",
            "account_type": "expense",
            "sub_type": "other_expense"
        }),
    )
    .await;

    // 1. Standard posted entry with apostrophe + CRLF + Unicode in line memo.
    let entry1 = create_and_post(
        &app,
        &owner,
        company,
        "2026-03-10",
        Some("Initial sale"),
        json!([
            { "account_id": cash_id, "side": "debit", "amount": 10_000, "memo": "'literal,\r\nwith Unicode £" },
            { "account_id": rev_id, "side": "credit", "amount": 10_000 }
        ]),
    )
    .await;

    // 2. Posted entry later reversed on the same date -> reversed original + reversing entry.
    let entry2 = create_and_post(
        &app,
        &owner,
        company,
        "2026-03-11",
        Some("Mistaken entry"),
        json!([
            { "account_id": legacy_exp_id, "side": "debit", "amount": 5_000 },
            { "account_id": cash_id, "side": "credit", "amount": 5_000 }
        ]),
    )
    .await;
    let reversed = TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": entry2 }))
            .await,
    );
    let reversal_id = Uuid::parse_str(reversed["reversal"]["id"].as_str().unwrap()).unwrap();

    // 3. Future-dated posted entry (after snapshot date 2026-03-15): exported in source CSVs, excluded from reports.
    let future_entry = create_and_post(
        &app,
        &owner,
        company,
        "2026-06-15",
        Some("Future revenue"),
        json!([
            { "account_id": cash_id, "side": "debit", "amount": 20_000 },
            { "account_id": rev_id, "side": "credit", "amount": 20_000 }
        ]),
    )
    .await;

    // 4. Draft entry (must NEVER appear anywhere in the archive).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-03-12",
                "memo": "SECRET DRAFT NEVER EXPORTED",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 99_999 },
                    { "account_id": rev_id, "side": "credit", "amount": 99_999 }
                ]
            }),
        )
        .await,
    );

    // Deactivate legacy expense account (zero balance after reversal): v2 keeps it in trial_balance.csv.
    TestApp::ok(
        app.run(&owner, company, "account.deactivate", json!({ "id": legacy_exp_id }))
            .await,
    );

    // Live trial balance as of snapshot date for direct comparison.
    let live_tb = TestApp::ok(app.run(&owner, company, "report.trial_balance", empty()).await);

    // Generate the ledger export.
    let created = TestApp::ok(app.run(&owner, company, "ledger_export.create", empty()).await);
    let exp = &created["export"];
    assert_eq!(exp["format_version"], FORMAT_VERSION);
    assert_eq!(exp["as_of"], "2026-03-15");
    assert_eq!(exp["filename"], format!("visibooks-ledger-{company}-2026-03-15.zip"));
    assert!(exp.get("blob_key").is_none(), "internal blob_key must not be exposed");
    let export_id = Uuid::parse_str(exp["id"].as_str().unwrap()).unwrap();
    let expected_sha = exp["sha256"].as_str().unwrap().to_owned();
    assert_eq!(expected_sha.len(), 64);
    let expected_byte_size = exp["byte_size"].as_i64().unwrap();
    assert!(expected_byte_size > 0);
    assert!(exp["uncompressed_bytes"].as_i64().unwrap() > 0);

    let download_url = created["download_url"].as_str().unwrap().to_owned();
    assert!(download_url.starts_with("/api/blobs/download?token="));
    assert_eq!(created["download_url_expires_at"], json!(now + Duration::hours(1)));

    // Verify ledger_export.generated audit event.
    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    let gen_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "ledger_export.generated")
        .expect("ledger_export.generated event recorded");
    assert_eq!(gen_event["entity_id"], export_id.to_string());
    assert_eq!(gen_event["payload"]["export_id"], export_id.to_string());
    assert_eq!(gen_event["payload"]["sha256"], expected_sha);
    assert_eq!(gen_event["payload"]["byte_size"], expected_byte_size);
    assert_eq!(gen_event["payload"]["format_version"], FORMAT_VERSION);

    // Download the ZIP via the existing blob download route.
    let (status, headers, zip_bytes) = get_http(&app, &download_url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/zip");
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        format!("attachment; filename=\"visibooks-ledger-{company}-2026-03-15.zip\"").as_str()
    );
    assert_eq!(headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
    assert_eq!(&zip_bytes[..4], b"PK\x03\x04", "response must be a real ZIP");
    assert_eq!(zip_bytes.len() as i64, expected_byte_size);
    assert_eq!(hex::encode(Sha256::digest(&zip_bytes)), expected_sha);

    // Unzip and inspect all 9 files + manifest hashes.
    let files = unzip_all(&zip_bytes);
    assert_eq!(files.len(), 9);
    for (name, bytes) in &files {
        let text = std::str::from_utf8(bytes).expect("every archive file is UTF-8");
        assert!(
            !text.contains("SECRET DRAFT NEVER EXPORTED"),
            "draft leaked into {name}"
        );
        if name.ends_with(".csv") {
            assert!(text.ends_with("\r\n"), "{name} must use CRLF line endings");
        }
    }

    let manifest: ExportManifest = serde_json::from_slice(&files["manifest.json"]).expect("parse manifest.json");
    assert_eq!(manifest.format, FORMAT_NAME);
    assert_eq!(manifest.version, FORMAT_VERSION);
    assert_eq!(manifest.export_id, export_id);
    assert_eq!(manifest.company.id, company);
    assert_eq!(manifest.reports.as_of, NaiveDate::from_ymd_opt(2026, 3, 15).unwrap());
    assert_eq!(manifest.reports.from, NaiveDate::from_ymd_opt(2026, 3, 10).unwrap());
    assert!(manifest.verification.trial_balance_matches);
    assert!(manifest.verification.general_ledger_matches);
    assert!(manifest.verification.in_balance);
    assert_eq!(manifest.verification.difference_minor, 0);
    assert_eq!(manifest.verification.total_debits_minor, 20_000);
    assert_eq!(manifest.verification.total_credits_minor, 20_000);
    assert!(!manifest.files.contains_key("manifest.json"));

    for (name, meta) in &manifest.files {
        let content = files.get(name).unwrap_or_else(|| panic!("missing file {name}"));
        assert_eq!(content.len(), meta.bytes, "byte count mismatch for {name}");
        assert_eq!(
            hex::encode(Sha256::digest(content)),
            meta.sha256,
            "sha256 mismatch for {name}"
        );
        if let Some(expected_rows) = meta.rows {
            let (headers, rows) = parse_csv(std::str::from_utf8(content).unwrap()).unwrap();
            assert_eq!(rows.len(), expected_rows, "row count mismatch for {name}");
            assert_eq!(Some(headers), meta.columns, "columns mismatch for {name}");
        }
    }

    // Check escaping and allowlisted values in accounts.csv, journal_entries.csv, journal_lines.csv.
    let (_, acct_rows) = parse_csv(std::str::from_utf8(&files["accounts.csv"]).unwrap()).unwrap();
    assert_eq!(acct_rows.len(), 4);
    assert_eq!(acct_rows[0][1].as_deref(), Some("'0010"));
    assert_eq!(acct_rows[0][2].as_deref(), Some("'=UNTRUSTED()"));
    assert_eq!(acct_rows[0][3].as_deref(), Some("asset"));
    assert_eq!(
        acct_rows[2][6].as_deref(),
        Some(rev_id.to_string().as_str()),
        "parent_id preserved"
    );
    assert_eq!(acct_rows[3][5].as_deref(), Some("false"), "inactive account preserved");

    let (_, entry_rows) = parse_csv(std::str::from_utf8(&files["journal_entries.csv"]).unwrap()).unwrap();
    let exported_entry_ids: Vec<Uuid> = entry_rows
        .iter()
        .map(|r| Uuid::parse_str(r[0].as_deref().unwrap()).unwrap())
        .collect();
    assert_eq!(exported_entry_ids.len(), 4);
    assert!(exported_entry_ids.contains(&entry1));
    assert!(exported_entry_ids.contains(&entry2));
    assert!(exported_entry_ids.contains(&reversal_id));
    assert!(exported_entry_ids.contains(&future_entry));

    let (_, line_rows) = parse_csv(std::str::from_utf8(&files["journal_lines.csv"]).unwrap()).unwrap();
    let escaped_memo = line_rows
        .iter()
        .find_map(|r| r[4].as_deref().filter(|m| m.contains("Unicode")))
        .expect("Unicode/apostrophe memo present");
    assert_eq!(escaped_memo, "''literal,\r\nwith Unicode £");
    assert_eq!(unescape_csv_text(escaped_memo), "'literal,\r\nwith Unicode £");

    // Independently recompute Trial Balance directly from the unzipped CSV files
    // and assert it equals both trial_balance.csv and live report.trial_balance!
    let tb_accounts: Vec<TrialBalanceAccount> = acct_rows
        .iter()
        .map(|r| TrialBalanceAccount {
            id: Uuid::parse_str(r[0].as_deref().unwrap()).unwrap(),
            number: unescape_csv_text(r[1].as_deref().unwrap()).to_owned(),
            name: unescape_csv_text(r[2].as_deref().unwrap()).to_owned(),
            account_type: AccountType::parse(r[3].as_deref().unwrap()).unwrap(),
            normal_balance: NormalBalance::parse(r[4].as_deref().unwrap()).unwrap(),
            active: r[5].as_deref().unwrap() == "true",
        })
        .collect();
    let entry_meta: HashMap<Uuid, (NaiveDate, EntryStatus, EntryType)> = entry_rows
        .iter()
        .map(|r| {
            (
                Uuid::parse_str(r[0].as_deref().unwrap()).unwrap(),
                (
                    NaiveDate::parse_from_str(r[2].as_deref().unwrap(), "%Y-%m-%d").unwrap(),
                    EntryStatus::parse(r[4].as_deref().unwrap()).unwrap(),
                    EntryType::parse(r[5].as_deref().unwrap()).unwrap(),
                ),
            )
        })
        .collect();
    let posted_lines: Vec<PostedLine> = line_rows
        .iter()
        .map(|r| {
            let entry_id = Uuid::parse_str(r[1].as_deref().unwrap()).unwrap();
            let account_id = Uuid::parse_str(r[2].as_deref().unwrap()).unwrap();
            let dr: i64 = r[5].as_deref().unwrap().parse().unwrap();
            let cr: i64 = r[6].as_deref().unwrap().parse().unwrap();
            let (side, amount) = if dr > 0 {
                (Side::Debit, Cents(dr))
            } else {
                (Side::Credit, Cents(cr))
            };
            let (date, status, entry_type) = entry_meta[&entry_id];
            PostedLine {
                account_id,
                side,
                amount,
                date,
                status,
                entry_type,
            }
        })
        .collect();

    let csv_tb = ledger::trial_balance(&posted_lines, &tb_accounts, manifest.reports.as_of).unwrap();
    assert_eq!(csv_tb.total_debits.0, live_tb["total_debits"].as_i64().unwrap());
    assert_eq!(csv_tb.total_credits.0, live_tb["total_credits"].as_i64().unwrap());
    assert_eq!(csv_tb.in_balance, live_tb["in_balance"].as_bool().unwrap());

    let (_, tb_csv_rows) = parse_csv(std::str::from_utf8(&files["trial_balance.csv"]).unwrap()).unwrap();
    let live_tb_rows = live_tb["accounts"].as_array().unwrap();
    assert_eq!(tb_csv_rows.len(), live_tb_rows.len());
    assert_eq!(tb_csv_rows.len(), 3, "inactive account with activity retained in v2 TB");
    for (csv_row, live_row) in tb_csv_rows.iter().zip(live_tb_rows.iter()) {
        assert_eq!(csv_row[0].as_deref().unwrap(), live_row["account_id"].as_str().unwrap());
        assert_eq!(
            unescape_csv_text(csv_row[1].as_deref().unwrap()),
            live_row["account_number"].as_str().unwrap()
        );
        assert!(csv_row[1].as_deref().unwrap().starts_with('\''));
        assert_eq!(
            unescape_csv_text(csv_row[2].as_deref().unwrap()),
            live_row["account_name"].as_str().unwrap()
        );
        assert_eq!(
            csv_row[5].as_deref().unwrap() == "true",
            live_row["active"].as_bool().unwrap()
        );
        assert_eq!(
            csv_row[6].as_deref().unwrap().parse::<i64>().unwrap(),
            live_row["debit_total"].as_i64().unwrap()
        );
        assert_eq!(
            csv_row[7].as_deref().unwrap().parse::<i64>().unwrap(),
            live_row["credit_total"].as_i64().unwrap()
        );
        assert_eq!(
            csv_row[8].as_deref().unwrap().parse::<i64>().unwrap(),
            live_row["balance"].as_i64().unwrap()
        );
    }

    // Verify general_ledger_balances.csv covers all 4 accounts (including zero-activity 4010
    // and deactivated 5000) and matches report.general_ledger closing balances.
    let (_, gl_bal_rows) = parse_csv(std::str::from_utf8(&files["general_ledger_balances.csv"]).unwrap()).unwrap();
    assert_eq!(gl_bal_rows.len(), 4);
    for bal_row in &gl_bal_rows {
        let acct_id = Uuid::parse_str(bal_row[0].as_deref().unwrap()).unwrap();
        let opening: i64 = bal_row[1].as_deref().unwrap().parse().unwrap();
        let closing: i64 = bal_row[2].as_deref().unwrap().parse().unwrap();
        assert_eq!(opening, 0);
        let live_gl = TestApp::ok(
            app.run(
                &owner,
                company,
                "report.general_ledger",
                json!({
                    "account_id": acct_id,
                    "from": "2026-03-10",
                    "to": "2026-03-15"
                }),
            )
            .await,
        );
        assert_eq!(closing, live_gl["closing_balance"].as_i64().unwrap());
        if acct_id == child_rev_id || acct_id == legacy_exp_id {
            assert_eq!(closing, 0);
        } else {
            assert_eq!(closing, 10_000);
        }
    }

    // Expiry check & ledger_export.list mints a fresh downloadable URL.
    app.set_now(now + Duration::seconds(3601));
    let (exp_status, _, exp_body) = get_http(&app, &download_url).await;
    assert_eq!(exp_status, StatusCode::FORBIDDEN);
    let exp_json: Value = serde_json::from_slice(&exp_body).unwrap();
    assert_eq!(exp_json["error"]["code"], "download_token_expired");

    let listed = TestApp::ok(app.run(&owner, company, "ledger_export.list", empty()).await);
    let exports = listed["exports"].as_array().unwrap();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0]["id"], export_id.to_string());
    assert_eq!(exports[0]["sha256"], expected_sha);
    let fresh_url = exports[0]["download_url"].as_str().unwrap();
    let (fresh_status, _, fresh_bytes) = get_http(&app, fresh_url).await;
    assert_eq!(fresh_status, StatusCode::OK);
    assert_eq!(fresh_bytes, zip_bytes);
}

#[tokio::test]
async fn empty_books_export_succeeds_cleanly() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    let res = TestApp::ok(app.run(&owner, company, "ledger_export.create", empty()).await);
    let download_url = res["download_url"].as_str().unwrap();
    let (status, _, zip_bytes) = get_http(&app, download_url).await;
    assert_eq!(status, StatusCode::OK);

    let files = unzip_all(&zip_bytes);
    let manifest: ExportManifest = serde_json::from_slice(&files["manifest.json"]).unwrap();
    assert_eq!(manifest.verification.total_debits_minor, 0);
    assert_eq!(manifest.verification.total_credits_minor, 0);
    assert!(manifest.verification.in_balance);
    assert_eq!(manifest.files["trial_balance.csv"].rows, Some(0));
    assert_eq!(manifest.files["general_ledger.csv"].rows, Some(0));
    assert_eq!(manifest.files["journal_entries.csv"].rows, Some(0));
}

#[tokio::test]
async fn permissions_and_mcp_enforce_owner_or_admin_and_block_agents() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;

    let company = app.company(&owner).await;
    app.grant(company, &admin, Role::Admin).await;
    app.grant(company, &accountant, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent, agent_key) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // Owner and Admin succeed on create and list.
    TestApp::ok(app.run(&owner, company, "ledger_export.create", empty()).await);
    TestApp::ok(app.run(&admin, company, "ledger_export.create", empty()).await);
    let admin_list = TestApp::ok(app.run(&admin, company, "ledger_export.list", empty()).await);
    assert_eq!(admin_list["exports"].as_array().unwrap().len(), 2);

    // Accountant and Viewer are refused on both create and list.
    assert_eq!(
        code(app.run(&accountant, company, "ledger_export.create", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&accountant, company, "ledger_export.list", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, company, "ledger_export.create", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, company, "ledger_export.list", empty()).await),
        "forbidden"
    );

    // Stranger gets not_found without revealing company existence.
    assert_eq!(
        code(app.run(&stranger, company, "ledger_export.create", empty()).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&stranger, company, "ledger_export.list", empty()).await),
        "not_found"
    );

    // Agent key is refused on both commands and neither tool appears in MCP tools/list.
    assert_eq!(
        code(app.run(&agent, company, "ledger_export.create", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, company, "ledger_export.list", empty()).await),
        "forbidden"
    );

    let mcp_list = mcp(
        &app,
        &agent_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool_names: Vec<&str> = mcp_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!tool_names.contains(&"ledger_export_create"));
    assert!(!tool_names.contains(&"ledger_export_list"));

    // Invalid inputs are rejected cleanly.
    assert_eq!(
        code(
            app.run(&owner, company, "ledger_export.create", json!({ "extra": true }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "ledger_export.list", json!({ "limit": 0 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "ledger_export.list", json!({ "limit": 201 }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn company_isolation_and_preview_leaves_no_row_event_or_blob() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company_a = app.company(&alice).await;
    let company_b = app.company(&alice).await;
    app.open_books(&alice, company_a, "2026-01-01").await;
    app.open_books(&alice, company_b, "2026-01-01").await;

    create_account(
        &app,
        &alice,
        company_a,
        json!({ "number": "1000", "name": "Alpha Cash", "account_type": "asset" }),
    )
    .await;
    create_account(
        &app,
        &alice,
        company_b,
        json!({ "number": "1000", "name": "Beta Secret Cash", "account_type": "asset" }),
    )
    .await;

    // Preview writes nothing to DB, event log, or blob storage.
    let preview = TestApp::ok(app.preview(&alice, company_a, "ledger_export.create", empty()).await);
    assert_eq!(preview["preview"], true);
    assert!(preview.get("download_url").is_none());
    let preview_id = Uuid::parse_str(preview["export"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        app.state
            .blobs
            .get(&ledger_export::blob_key(company_a, preview_id))
            .await
            .unwrap(),
        None,
        "preview must not store a blob"
    );
    let after_preview = TestApp::ok(app.run(&alice, company_a, "ledger_export.list", empty()).await);
    assert_eq!(after_preview["exports"].as_array().unwrap().len(), 0);

    // Real export of A contains only A's data and is invisible from B.
    let created = TestApp::ok(app.run(&alice, company_a, "ledger_export.create", empty()).await);
    let (_, _, zip_bytes) = get_http(&app, created["download_url"].as_str().unwrap()).await;
    let files = unzip_all(&zip_bytes);
    let accounts_csv = std::str::from_utf8(&files["accounts.csv"]).unwrap();
    assert!(accounts_csv.contains("Alpha Cash"));
    assert!(!accounts_csv.contains("Beta Secret Cash"));

    let b_exports = TestApp::ok(app.run(&alice, company_b, "ledger_export.list", empty()).await);
    assert_eq!(b_exports["exports"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn advisory_lock_blocks_concurrent_export_per_company_and_releases_afterward() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;

    // Hold company A's export advisory lock on a separate transaction.
    let mut lock_tx = app.store.begin(company_a).await.unwrap();
    assert!(store_exports::try_lock_company(&mut lock_tx, company_a).await.unwrap());

    // Concurrent export on company A is immediately refused with export_in_progress
    // and records no export row or event.
    assert_eq!(
        code(app.run(&owner, company_a, "ledger_export.create", empty()).await),
        "export_in_progress"
    );
    let a_list = TestApp::ok(app.run(&owner, company_a, "ledger_export.list", empty()).await);
    assert_eq!(a_list["exports"].as_array().unwrap().len(), 0);

    // Company B can still export concurrently while company A holds its lock.
    TestApp::ok(app.run(&owner, company_b, "ledger_export.create", empty()).await);

    // Release company A's lock -> company A can now export cleanly.
    lock_tx.rollback().await.unwrap();
    TestApp::ok(app.run(&owner, company_a, "ledger_export.create", empty()).await);
}

#[tokio::test]
async fn repeatable_read_snapshot_isolates_concurrent_account_rename_and_new_posting() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
    app.set_now(now);

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let cash_id = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "0010", "name": "=UNTRUSTED()", "account_type": "asset" }),
    )
    .await;
    let rev_id = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "4000", "name": "Sales", "account_type": "revenue" }),
    )
    .await;

    let posted_id = create_and_post(
        &app,
        &owner,
        company,
        "2026-03-10",
        Some("Before snapshot"),
        json!([
            { "account_id": cash_id, "side": "debit", "amount": 10_000 },
            { "account_id": rev_id, "side": "credit", "amount": 10_000 }
        ]),
    )
    .await;

    let draft_res = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-03-12",
                "memo": "Posted after snapshot",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 20_000 },
                    { "account_id": rev_id, "side": "credit", "amount": 20_000 }
                ]
            }),
        )
        .await,
    );
    let draft_id = Uuid::parse_str(draft_res["journal_entry"]["id"].as_str().unwrap()).unwrap();

    // Begin REPEATABLE READ, READ ONLY snapshot and load source tables.
    let mut snap_tx = app.store.begin_repeatable_read_only(company).await.unwrap();
    let loaded = store_exports::load_snapshot(&mut snap_tx, company, ExportLimits::DEFAULT)
        .await
        .unwrap();

    // Commit mutations on another connection while the snapshot transaction is open.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "account.update",
            json!({ "id": cash_id, "name": "Changed after snapshot" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, company, "journal.post", json!({ "id": draft_id }))
            .await,
    );

    // Load live reports inside the SAME snapshot transaction: must see pre-commit state.
    let as_of = now.date_naive();
    let from = ledger_export::earliest_eligible_date(&loaded.snapshot.journal_entries, as_of);
    let account_order: Vec<Uuid> = loaded.snapshot.accounts.iter().map(|a| a.id).collect();
    let (live_tb, live_gl) = store_exports::load_live_reports(&mut snap_tx, from, as_of, &account_order)
        .await
        .unwrap();
    snap_tx.rollback().await.unwrap();

    let built = ledger_export::build_export_files(
        visibooks_store::new_id(),
        &loaded.snapshot,
        &live_tb,
        &live_gl,
        now,
        &loaded.database_snapshot,
        ExportLimits::DEFAULT,
    )
    .unwrap();

    // Snapshot saw only the original name and original 10_000 posting.
    assert_eq!(built.manifest.verification.total_debits_minor, 10_000);
    assert_eq!(loaded.snapshot.journal_entries.len(), 1);
    assert_eq!(loaded.snapshot.journal_entries[0].id, posted_id);
    for (_, bytes) in &built.files {
        let text = std::str::from_utf8(bytes).unwrap();
        assert!(!text.contains("Changed after snapshot"));
        assert!(!text.contains("Posted after snapshot"));
    }

    // Meanwhile the live DB has the committed post-snapshot changes.
    let live_after = TestApp::ok(app.run(&owner, company, "report.trial_balance", empty()).await);
    assert_eq!(live_after["total_debits"], 30_000);
}

#[tokio::test]
async fn store_limits_refuse_excessive_rows_and_expanded_source_bytes_without_truncating() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let cash_id = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let rev_id = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "4000", "name": "Sales", "account_type": "revenue" }),
    )
    .await;

    // Large compressible memo to verify expanded-text bounding in Postgres.
    let big_memo = "x".repeat(20_000);
    create_and_post(
        &app,
        &owner,
        company,
        "2026-01-15",
        Some(&big_memo),
        json!([
            { "account_id": cash_id, "side": "debit", "amount": 1_000 },
            { "account_id": rev_id, "side": "credit", "amount": 1_000 }
        ]),
    )
    .await;

    // Row limit exceeded (2 accounts > max_rows_per_table = 1).
    let mut tx = app.store.begin_repeatable_read_only(company).await.unwrap();
    let row_err = store_exports::load_snapshot(
        &mut tx,
        company,
        ExportLimits {
            max_rows_per_table: 1,
            ..ExportLimits::DEFAULT
        },
    )
    .await
    .unwrap_err();
    tx.rollback().await.unwrap();
    assert!(matches!(row_err, SnapshotLoadError::TooLarge(_)), "got {row_err:?}");

    // Expanded source byte limit exceeded (20KB memo > max_source_bytes = 5KB).
    let mut tx = app.store.begin_repeatable_read_only(company).await.unwrap();
    let bytes_err = store_exports::load_snapshot(
        &mut tx,
        company,
        ExportLimits {
            max_source_bytes: 5_000,
            ..ExportLimits::DEFAULT
        },
    )
    .await
    .unwrap_err();
    tx.rollback().await.unwrap();
    assert!(matches!(bytes_err, SnapshotLoadError::TooLarge(_)), "got {bytes_err:?}");
}

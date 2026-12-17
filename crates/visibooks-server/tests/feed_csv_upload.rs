mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::feed_csv::{self, MAX_FEED_CSV_BYTES, MAX_FEED_CSV_ROWS};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

fn b64(s: &str) -> String {
    BASE64_STANDARD.encode(s.as_bytes())
}

async fn setup_csv_feed(app: &TestApp, actor: &Actor, company: Uuid) -> (Uuid, Uuid) {
    let checking = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({ "name": "Operating Checking", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let account_id = Uuid::parse_str(checking["account"]["id"].as_str().unwrap()).unwrap();
    let conn = TestApp::ok(
        app.run(
            actor,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [account_id] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();
    (connection_id, feed_id)
}

#[tokio::test]
async fn preview_confirm_get_list_and_presigned_downloads() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (_conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    let csv = "\u{feff}Date,Description,Amount,Running_Balance\n\
               2026-01-10,Coffee Shop,-4.50,1000.00\n\
               2026-01-12,Client Deposit,250.00,1250.00\n\
               2026-02-01,Software Plan,-29.99,1220.01\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": feed_id,
                "filename": "jan-feb.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );

    let upload_id = Uuid::parse_str(prev["feed_csv_upload_id"].as_str().unwrap()).unwrap();
    assert_eq!(prev["reused_session"], false);
    assert_eq!(prev["prior_upload_id"], Value::Null);
    assert_eq!(prev["has_balance"], true);
    assert_eq!(prev["has_txn_id"], false);
    assert_eq!(prev["new_count"], 3);
    assert_eq!(prev["duplicate_count"], 0);
    assert_eq!(prev["cross_source_count"], 0);
    assert_eq!(prev["error_count"], 0);
    assert_eq!(
        prev["stats"]["date_range"],
        json!({ "min": "2026-01-10", "max": "2026-02-01" })
    );
    assert_eq!(prev["stats"]["count_by_month"], json!({ "2026-01": 2, "2026-02": 1 }));
    assert_eq!(prev["stats"]["opening_balance_cents"], 100_000);
    assert_eq!(prev["stats"]["closing_balance_cents"], 122_001);
    assert_eq!(prev["prior_ranges"], json!([]));

    // Re-previewing the same file while still `previewed` reuses the active preview session.
    let prev2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": feed_id,
                "filename": "jan-feb-renamed.csv",
                "content_base64": b64(csv),
            }),
        )
        .await,
    );
    assert_eq!(prev2["feed_csv_upload_id"], upload_id.to_string());
    assert_eq!(prev2["reused_session"], true);

    // Before confirm, `get` returns an original download URL and NO normalized URL.
    let before = TestApp::ok(
        app.run(&owner, company, "feed_csv_upload.get", json!({ "id": upload_id }))
            .await,
    );
    assert!(before["original_download_url"].as_str().is_some());
    assert_eq!(before["normalized_download_url"], Value::Null);

    // Confirm all 3 rows.
    let confirmed = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0, 1, 2] }),
        )
        .await,
    );
    assert_eq!(confirmed["imported_count"], 3);
    assert_eq!(confirmed["duplicate_count"], 0);
    assert_eq!(confirmed["error_count"], 0);
    assert_eq!(confirmed["post_import_failed"], false);
    assert_eq!(confirmed["idempotent_replay"], false);
    assert_eq!(confirmed["imported_transaction_ids"].as_array().unwrap().len(), 3);
    assert_eq!(confirmed["feed_csv_upload"]["status"], "imported");
    assert_eq!(confirmed["feed_csv_upload"]["min_date"], "2026-01-10");
    assert_eq!(confirmed["feed_csv_upload"]["max_date"], "2026-02-01");
    assert_eq!(
        confirmed["feed_csv_upload"]["confirm_digest"],
        feed_csv::compute_confirm_digest(&[0, 1, 2])
    );

    // Transactions are now in the bank inbox as pending with mapped_values in raw_payload.
    let inbox = TestApp::ok(
        app.run(
            &owner,
            company,
            "bank_transaction.list",
            json!({ "feed_account_id": feed_id, "status": "pending" }),
        )
        .await,
    );
    assert_eq!(inbox["transactions"].as_array().unwrap().len(), 3);

    // After confirm, `get` returns BOTH 5-minute presigned download URLs and both download cleanly!
    let after = TestApp::ok(
        app.run(&owner, company, "feed_csv_upload.get", json!({ "id": upload_id }))
            .await,
    );
    let orig_url = after["original_download_url"].as_str().unwrap();
    let norm_url = after["normalized_download_url"].as_str().unwrap();

    let router = visibooks_server::router(app.state.clone());

    let orig_resp = router
        .clone()
        .oneshot(Request::builder().uri(orig_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(orig_resp.status(), StatusCode::OK);
    let orig_body = orig_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(std::str::from_utf8(&orig_body).unwrap(), feed_csv::strip_bom(csv));

    let norm_resp = router
        .clone()
        .oneshot(Request::builder().uri(norm_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(norm_resp.status(), StatusCode::OK);
    let norm_body = norm_resp.into_body().collect().await.unwrap().to_bytes();
    let norm_json: Value = serde_json::from_slice(&norm_body).unwrap();
    assert_eq!(norm_json["fingerprint_tier"], "balance");
    assert_eq!(norm_json["rows"].as_array().unwrap().len(), 3);

    // Presigned URL expires after 5 minutes (300s).
    app.set_now(app.now() + Duration::seconds(301));
    let expired_resp = router
        .oneshot(Request::builder().uri(orig_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(expired_resp.status(), StatusCode::FORBIDDEN);

    // `list` filters by feed_account_id and status.
    let listed = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.list",
            json!({ "feed_account_id": feed_id, "status": "imported" }),
        )
        .await,
    );
    assert_eq!(listed["feed_csv_uploads"].as_array().unwrap().len(), 1);
    assert_eq!(listed["feed_csv_uploads"][0]["id"], upload_id.to_string());
}

#[tokio::test]
async fn confirm_is_idempotent_for_same_selection_and_conflicts_on_different_selection() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (_conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    let csv = "Date,Description,Amount\n\
               2026-01-15,Transaction 0,-10.00\n\
               2026-01-15,Transaction 1,-20.00\n\
               2026-01-15,Transaction 2,-30.00\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "t.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload_id = prev["feed_csv_upload_id"].as_str().unwrap();

    // First confirm with [0, 1]
    let first = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0, 1] }),
        )
        .await,
    );
    assert_eq!(first["imported_count"], 2);

    // Second confirm with [1, 0] (same selection, different order) -> idempotent!
    let replay = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [1, 0] }),
        )
        .await,
    );
    assert_eq!(replay["idempotent_replay"], true);
    assert_eq!(replay["imported_count"], 2);
    assert_eq!(replay["imported_transaction_ids"].as_array().unwrap().len(), 2);

    // Third confirm with different selection [0, 2] -> 409 Conflict!
    let err = app
        .run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0, 2] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "confirm_selection_conflict");
    assert_eq!(err.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn reuploading_already_imported_file_creates_new_linked_preview_session() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (_conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    let csv = "Date,Description,Amount\n\
               2026-02-01,First,-12.00\n\
               2026-02-02,Second,-15.00\n";

    // Upload 1: import only row 0.
    let prev1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "feb.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload1_id = prev1["feed_csv_upload_id"].as_str().unwrap().to_owned();
    let conf1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": &upload1_id, "row_indices": [0] }),
        )
        .await,
    );
    assert_eq!(conf1["imported_count"], 1);

    // Re-upload the exact same file: must NOT reset upload 1; creates a NEW session linked via prior_upload_id!
    app.set_now(app.now() + Duration::seconds(10));
    let prev2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "feb.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload2_id = prev2["feed_csv_upload_id"].as_str().unwrap().to_owned();
    assert_ne!(upload2_id, upload1_id);
    assert_eq!(prev2["reused_session"], false);
    assert_eq!(prev2["prior_upload_id"], upload1_id);
    assert_eq!(prev2["duplicate_count"], 1);
    assert_eq!(prev2["new_count"], 1);
    assert_eq!(prev2["rows"][0]["status"], "duplicate");
    assert_eq!(prev2["rows"][0]["selected_by_default"], false);
    assert_eq!(prev2["rows"][1]["status"], "new");
    assert_eq!(prev2["rows"][1]["selected_by_default"], true);

    // Upload 1 remained `imported` untouched!
    let get1 = TestApp::ok(
        app.run(&owner, company, "feed_csv_upload.get", json!({ "id": &upload1_id }))
            .await,
    );
    assert_eq!(get1["feed_csv_upload"]["status"], "imported");
    assert_eq!(get1["feed_csv_upload"]["imported_count"], 1);

    // Confirming upload 2 with both rows [0, 1] skips row 0 (duplicate) and inserts row 1!
    let conf2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": &upload2_id, "row_indices": [0, 1] }),
        )
        .await,
    );
    assert_eq!(conf2["imported_count"], 1);
    assert_eq!(conf2["duplicate_count"], 1);

    // Third upload of the same file confirmed with [0, 1] skips both rows cleanly (matches confirm_spec).
    app.set_now(app.now() + Duration::seconds(10));
    let prev3 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "feb.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    let upload3_id = prev3["feed_csv_upload_id"].as_str().unwrap();
    assert_eq!(prev3["prior_upload_id"], upload2_id);
    let conf3 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload3_id, "row_indices": [0, 1] }),
        )
        .await,
    );
    assert_eq!(conf3["imported_count"], 0);
    assert_eq!(conf3["duplicate_count"], 2);
}

#[tokio::test]
async fn cross_upload_overlap_and_intra_batch_repeats_dedupe_cleanly() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (_conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    // Fixture 09: 3 identical coffees + 1 lunch -> all 4 import cleanly.
    let csv09 = "Date,Description,Amount\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-02,Lunch,-15.00\n";
    let p09 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "09.csv", "content_base64": b64(csv09) }),
        )
        .await,
    );
    assert_eq!(p09["new_count"], 4);
    assert!(
        p09["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("3 rows have identical"))
    );
    let c09 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": p09["feed_csv_upload_id"], "row_indices": [0, 1, 2, 3] }),
        )
        .await,
    );
    assert_eq!(c09["imported_count"], 4);

    // Fixture 10: overlaps Lunch (exact fp dup) + Morning Coffee (different seq -> cross_source warning) + 1 New!
    let csv10 = "Date,Description,Amount\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-02,Lunch,-15.00\n\
                 2026-09-03,New Transaction,-20.00\n";
    let p10 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "10.csv", "content_base64": b64(csv10) }),
        )
        .await,
    );
    assert_eq!(p10["rows"][0]["status"], "cross_source");
    assert_eq!(p10["rows"][0]["selected_by_default"], true);
    assert_eq!(p10["rows"][1]["status"], "duplicate");
    assert_eq!(p10["rows"][1]["selected_by_default"], false);
    assert_eq!(p10["rows"][2]["status"], "new");
    assert_eq!(p10["rows"][2]["selected_by_default"], true);
}

#[tokio::test]
async fn cross_source_warning_keeps_row_selected_and_allows_import_with_invert_signs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    // Seed an existing transaction from another source on the same date & amount.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        bank_transactions::insert_imported(
            &mut tx,
            company,
            &NewImportedTransaction {
                connection_id: conn_id,
                feed_account_id: feed_id,
                external_id: "api_txn_existing_1",
                posted_on: NaiveDate::from_ymd_opt(2026, 3, 10).unwrap(),
                description: Some("Original Coffee"),
                amount: Cents(-500),
                currency: "USD",
                raw_payload: &json!({}),
                memo: None,
                contact_id: None,
                batch_ref: None,
            },
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let csv = "Date,Description,Amount\n\
               2026-03-10,Second Coffee Same Day,-5.00\n\
               2026-03-11,Refund,25.00\n";

    let prev = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_id, "filename": "march.csv", "content_base64": b64(csv) }),
        )
        .await,
    );
    assert_eq!(prev["cross_source_count"], 1);
    assert_eq!(prev["new_count"], 1);
    assert_eq!(prev["duplicate_count"], 0);
    assert_eq!(prev["rows"][0]["status"], "cross_source");
    assert_eq!(prev["rows"][0]["dedupe_kind"], "cross_source");
    assert_eq!(prev["rows"][0]["selected_by_default"], true);
    assert!(prev["rows"][0]["warning"].as_str().is_some());

    // Confirm both rows with invert_signs: true
    let conf = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": prev["feed_csv_upload_id"], "row_indices": [0, 1], "invert_signs": true }),
        )
        .await,
    );
    assert_eq!(conf["imported_count"], 2);

    let inbox = TestApp::ok(
        app.run(
            &owner,
            company,
            "bank_transaction.list",
            json!({ "feed_account_id": feed_id }),
        )
        .await,
    );
    let txns = inbox["transactions"].as_array().unwrap();
    let second_coffee = txns
        .iter()
        .find(|t| t["description"] == "Second Coffee Same Day")
        .unwrap();
    assert_eq!(second_coffee["amount_cents"], 500); // inverted from -500 -> +500
    let refund = txns.iter().find(|t| t["description"] == "Refund").unwrap();
    assert_eq!(refund["amount_cents"], -2500); // inverted from +2500 -> -2500
}

#[tokio::test]
async fn prior_ranges_lists_last_five_imported_uploads() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let (_conn_id, feed_id) = setup_csv_feed(&app, &owner, company).await;

    for month in 1u32..=6 {
        app.set_now(app.now() + Duration::seconds(10));
        let csv = format!(
            "Date,Description,Amount\n\
             2026-{month:02}-01,Start {month},-10.00\n\
             2026-{month:02}-15,Mid {month},-20.00\n"
        );
        let p = TestApp::ok(
            app.run(
                &owner,
                company,
                "feed_csv_upload.preview",
                json!({
                    "feed_account_id": feed_id,
                    "filename": format!("m{month:02}.csv"),
                    "content_base64": b64(&csv),
                }),
            )
            .await,
        );
        TestApp::ok(
            app.run(
                &owner,
                company,
                "feed_csv_upload.confirm",
                json!({ "id": p["feed_csv_upload_id"], "row_indices": [0, 1] }),
            )
            .await,
        );
    }

    app.set_now(app.now() + Duration::seconds(10));
    let p7 = TestApp::ok(
        app.run(
            &owner,
            company,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": feed_id,
                "filename": "m07.csv",
                "content_base64": b64("Date,Description,Amount\n2026-07-01,July,-5.00\n"),
            }),
        )
        .await,
    );
    let ranges = p7["prior_ranges"].as_array().unwrap();
    assert_eq!(ranges.len(), 5);
    assert_eq!(ranges[0]["filename"], "m06.csv");
    assert_eq!(ranges[0]["min_date"], "2026-06-01");
    assert_eq!(ranges[0]["max_date"], "2026-06-15");
    assert_eq!(ranges[4]["filename"], "m02.csv");
}

#[tokio::test]
async fn validation_limits_permissions_isolation_and_preview_rollback() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    let (agent_ro, _) = app.agent(company_a, &owner, &[Permission::Read]).await;
    let (agent_prep, _) = app
        .agent(company_a, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    let (_conn_a, feed_a) = setup_csv_feed(&app, &owner, company_a).await;
    let (_conn_b, feed_b) = setup_csv_feed(&app, &owner, company_b).await;

    let valid_csv = "Date,Description,Amount\n2026-01-15,Coffee,-5.00\n";

    // Cross-company feed_account_id is invisible due to forced RLS.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "feed_csv_upload.preview",
                json!({ "feed_account_id": feed_b, "filename": "x.csv", "content_base64": b64(valid_csv) }),
            )
            .await
        ),
        "not_found"
    );

    // Viewer and read-only agent cannot preview (Prepare permission required).
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "feed_csv_upload.preview",
                json!({ "feed_account_id": feed_a, "filename": "x.csv", "content_base64": b64(valid_csv) }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &agent_ro,
                company_a,
                "feed_csv_upload.preview",
                json!({ "feed_account_id": feed_a, "filename": "x.csv", "content_base64": b64(valid_csv) }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Missing required columns refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "feed_csv_upload.preview",
                json!({
                    "feed_account_id": feed_a,
                    "filename": "bad.csv",
                    "content_base64": b64("Foo,Bar,Baz\n1,2,3\n"),
                }),
            )
            .await
        ),
        "missing_required_columns"
    );

    // File > 10 MB refused with file_too_large.
    let huge = vec![b'a'; MAX_FEED_CSV_BYTES + 1];
    let huge_b64 = BASE64_STANDARD.encode(&huge);
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "feed_csv_upload.preview",
                json!({ "feed_account_id": feed_a, "filename": "huge.csv", "content_base64": huge_b64 }),
            )
            .await
        ),
        "file_too_large"
    );

    // File > 50,000 rows refused with too_many_rows.
    let mut big_csv = String::with_capacity((MAX_FEED_CSV_ROWS + 5) * 18);
    big_csv.push_str("Date,Description,Amount\n");
    for _ in 0..=MAX_FEED_CSV_ROWS {
        big_csv.push_str("2026-01-01,X,-1\n");
    }
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "feed_csv_upload.preview",
                json!({ "feed_account_id": feed_a, "filename": "many.csv", "content_base64": b64(&big_csv) }),
            )
            .await
        ),
        "too_many_rows"
    );

    // Command preview mode (`app.preview`) rolls back DB and does not write blob.
    let dry = TestApp::ok(
        app.preview(
            &agent_prep,
            company_a,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_a, "filename": "dry.csv", "content_base64": b64(valid_csv) }),
        )
        .await,
    );
    assert_eq!(dry["preview"], true);
    let listed = TestApp::ok(app.run(&owner, company_a, "feed_csv_upload.list", json!({})).await);
    assert_eq!(listed["feed_csv_uploads"].as_array().unwrap().len(), 0);
    let sha = feed_csv::sha256_hex(valid_csv.as_bytes());
    let key = feed_csv::raw_blob_key(company_a, &sha);
    assert!(app.state.blobs.get(&key).await.unwrap().is_none());

    // Agent with Prepare can preview and confirm; out-of-range row_indices refused as invalid_input.
    let real = TestApp::ok(
        app.run(
            &agent_prep,
            company_a,
            "feed_csv_upload.preview",
            json!({ "feed_account_id": feed_a, "filename": "ok.csv", "content_base64": b64(valid_csv) }),
        )
        .await,
    );
    let uid = real["feed_csv_upload_id"].as_str().unwrap();
    assert_eq!(
        code(
            app.run(
                &agent_prep,
                company_a,
                "feed_csv_upload.confirm",
                json!({ "id": uid, "row_indices": [] }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &agent_prep,
                company_a,
                "feed_csv_upload.confirm",
                json!({ "id": uid, "row_indices": [5] }),
            )
            .await
        ),
        "invalid_input"
    );
    let ok_confirm = TestApp::ok(
        app.run(
            &agent_prep,
            company_a,
            "feed_csv_upload.confirm",
            json!({ "id": uid, "row_indices": [0] }),
        )
        .await,
    );
    assert_eq!(ok_confirm["imported_count"], 1);
}

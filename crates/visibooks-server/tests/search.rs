mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, number: &str, name: &str, kind: &str) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({ "number": number, "name": name, "account_type": kind }),
        )
        .await,
    )["account"]
        .clone()
}

async fn create_journal_entry(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    debit_acct: &str,
    credit_acct: &str,
    entry_date: &str,
    memo: Option<&str>,
) -> Value {
    let mut input = json!({
        "entry_date": entry_date,
        "lines": [
            { "account_id": debit_acct, "side": "debit", "amount": 1000 },
            { "account_id": credit_acct, "side": "credit", "amount": 1000 }
        ]
    });
    if let Some(m) = memo {
        input["memo"] = json!(m);
    }
    TestApp::ok(app.run(actor, company, "journal.create", input).await)["journal_entry"].clone()
}

async fn enable_segmentation(app: &TestApp, actor: &Actor, company: Uuid) {
    TestApp::ok(
        app.run(
            actor,
            company,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );
}

async fn create_segment_type(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    code: &str,
    position: i32,
) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "segment_type.create",
            json!({ "name": name, "code": code, "position": position }),
        )
        .await,
    )["segment_type"]
        .clone()
}

async fn create_segment(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    segment_type_id: &str,
    name: &str,
    code: &str,
) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "segment.create",
            json!({ "segment_type_id": segment_type_id, "name": name, "code": code }),
        )
        .await,
    )["segment"]
        .clone()
}

async fn create_period(app: &TestApp, actor: &Actor, company: Uuid, name: &str, start: &str, end: &str) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    )["period"]
        .clone()
}

#[tokio::test]
async fn search_accounts_by_number_or_name_case_insensitively() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(&app, &owner, c, "1010", "Operating Cash", "asset").await;
    let petty = create_account(&app, &owner, c, "1020", "Petty CASH Drawer", "asset").await;
    let rent = create_account(&app, &owner, c, "6100", "Office Rent", "expense").await;

    // Match by name (case-insensitive substring), ordered by number ASC.
    let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "cAsH" })).await);
    assert_eq!(res["query"], "cAsH");
    let accounts = res["results"]["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(
        accounts[0],
        json!({
            "type": "account",
            "id": cash["id"],
            "label": "1010 - Operating Cash",
            "sublabel": "asset",
        })
    );
    assert_eq!(
        accounts[1],
        json!({
            "type": "account",
            "id": petty["id"],
            "label": "1020 - Petty CASH Drawer",
            "sublabel": "asset",
        })
    );

    // Match by number substring.
    let by_num = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "610" })).await);
    let num_hits = by_num["results"]["accounts"].as_array().unwrap();
    assert_eq!(num_hits.len(), 1);
    assert_eq!(num_hits[0]["id"], rent["id"]);
    assert_eq!(num_hits[0]["label"], "6100 - Office Rent");
    assert_eq!(num_hits[0]["sublabel"], "expense");
}

#[tokio::test]
async fn search_journal_entries_truncates_memo_and_returns_date_sublabel() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(&app, &owner, c, "1000", "Cash", "asset").await;
    let rev = create_account(&app, &owner, c, "4000", "Sales", "revenue").await;
    let cash_id = cash["id"].as_str().unwrap();
    let rev_id = rev["id"].as_str().unwrap();

    // 72-character memo -> truncated to 60 chars ending in "...".
    let long_memo = "Quarterly widget subscription renewal for enterprise consulting services";
    assert!(long_memo.chars().count() > 60);
    let older = create_journal_entry(&app, &owner, c, cash_id, rev_id, "2026-01-10", Some(long_memo)).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": older["id"] })).await);

    // Draft entry on a later date, exact 60 chars -> not truncated.
    let exact_60 = "Widget order 12345678901234567890123456789012345678901234567";
    assert_eq!(exact_60.chars().count(), 60);
    let newer = create_journal_entry(&app, &owner, c, cash_id, rev_id, "2026-02-05", Some(exact_60)).await;

    // Entry with null memo is ignored without error.
    create_journal_entry(&app, &owner, c, cash_id, rev_id, "2026-02-06", None).await;

    let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "WIDGET" })).await);
    let entries = res["results"]["journal_entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    // Newest entry_date first.
    assert_eq!(
        entries[0],
        json!({
            "type": "journal_entry",
            "id": newer["id"],
            "label": exact_60,
            "sublabel": "2026-02-05",
        })
    );

    let expected_truncated = format!("{}...", long_memo.chars().take(57).collect::<String>());
    assert_eq!(expected_truncated.chars().count(), 60);
    assert_eq!(
        entries[1],
        json!({
            "type": "journal_entry",
            "id": older["id"],
            "label": expected_truncated,
            "sublabel": "2026-01-10",
        })
    );
}

#[tokio::test]
async fn search_segments_and_segment_types_by_name() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    enable_segmentation(&app, &owner, c).await;

    let dept = create_segment_type(&app, &owner, c, "Department", "department", 1).await;
    let reg = create_segment_type(&app, &owner, c, "Regional Office", "regional_office", 0).await;

    let seg_north = create_segment(&app, &owner, c, reg["id"].as_str().unwrap(), "North Region", "north").await;
    let seg_south = create_segment(&app, &owner, c, reg["id"].as_str().unwrap(), "South Region", "south").await;
    let _seg_eng = create_segment(&app, &owner, c, dept["id"].as_str().unwrap(), "Engineering", "eng").await;

    // Searching "region" hits both the segment type ("Regional Office") and both segments.
    let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "region" })).await);

    let types = res["results"]["segment_types"].as_array().unwrap();
    assert_eq!(types.len(), 1);
    assert_eq!(
        types[0],
        json!({
            "type": "segment_type",
            "id": reg["id"],
            "label": "Regional Office",
            "sublabel": "regional_office",
        })
    );

    let segments = res["results"]["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(
        segments[0],
        json!({
            "type": "segment",
            "id": seg_north["id"],
            "label": "North Region",
            "sublabel": "Regional Office",
        })
    );
    assert_eq!(
        segments[1],
        json!({
            "type": "segment",
            "id": seg_south["id"],
            "label": "South Region",
            "sublabel": "Regional Office",
        })
    );
}

#[tokio::test]
async fn search_periods_by_name_ordered_newest_first() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "Fiscal Q1 Jan 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "Fiscal Q1 Feb 2026", "2026-02-01", "2026-02-28").await;
    let _mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;

    // Close Jan so we verify closed status appears in sublabel too.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan["id"] })).await);

    let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "fiscal q1" })).await);
    let periods = res["results"]["periods"].as_array().unwrap();
    assert_eq!(periods.len(), 2);
    assert_eq!(
        periods[0],
        json!({
            "type": "period",
            "id": feb["id"],
            "label": "Fiscal Q1 Feb 2026",
            "sublabel": "open",
        })
    );
    assert_eq!(
        periods[1],
        json!({
            "type": "period",
            "id": jan["id"],
            "label": "Fiscal Q1 Jan 2026",
            "sublabel": "closed",
        })
    );
}

#[tokio::test]
async fn queries_under_two_chars_after_trim_return_empty_not_error() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    create_account(&app, &owner, c, "1000", "Alpha Cash", "asset").await;

    for raw in ["", "   ", "a", "  a  ", "1", "é"] {
        let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": raw })).await);
        assert_eq!(res["query"], raw.trim());
        for key in [
            "contacts",
            "accounts",
            "invoices",
            "journal_entries",
            "bank_transactions",
            "segments",
            "segment_types",
            "periods",
        ] {
            assert_eq!(
                res["results"][key].as_array().unwrap().len(),
                0,
                "expected empty {key} for raw query {raw:?}"
            );
        }
    }

    // Trimmed 2-character query matches normally.
    let hit = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "  al  " })).await);
    assert_eq!(hit["query"], "al");
    assert_eq!(hit["results"]["accounts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn like_wildcards_are_escaped_and_match_literally() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let pct = create_account(&app, &owner, c, "4100", "50% Promo Discount", "revenue").await;
    let _not_pct = create_account(&app, &owner, c, "4101", "500 Standard Sales", "revenue").await;
    let _not_pct2 = create_account(&app, &owner, c, "4102", "50 Dollars Fee", "revenue").await;

    let under = create_account(&app, &owner, c, "5100", "Cost_Center Alpha", "expense").await;
    let _not_under = create_account(&app, &owner, c, "5101", "CostXCenter Alpha", "expense").await;

    let slash = create_account(&app, &owner, c, "5200", r"Branch A\B Allocation", "expense").await;
    let _not_slash = create_account(&app, &owner, c, "5201", "Branch AB Allocation", "expense").await;

    // `50%` matches literal `50%`, not `500` or `50 Dollars`.
    let pct_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "50%" })).await);
    let pct_hits = pct_res["results"]["accounts"].as_array().unwrap();
    assert_eq!(pct_hits.len(), 1);
    assert_eq!(pct_hits[0]["id"], pct["id"]);

    // `_` matches literal underscore, not arbitrary single char `X`.
    let under_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "cost_center" })).await);
    let under_hits = under_res["results"]["accounts"].as_array().unwrap();
    assert_eq!(under_hits.len(), 1);
    assert_eq!(under_hits[0]["id"], under["id"]);

    // `\` matches literal backslash.
    let slash_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": r"a\b" })).await);
    let slash_hits = slash_res["results"]["accounts"].as_array().unwrap();
    assert_eq!(slash_hits.len(), 1);
    assert_eq!(slash_hits[0]["id"], slash["id"]);

    // `%%` does not act as a wildcard matching everything.
    let wild_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "%%" })).await);
    assert_eq!(wild_res["results"]["accounts"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn per_type_cap_defaults_to_five_and_honors_limit_per_type_up_to_twenty() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let mut acct_ids = Vec::new();
    for i in 1..=22 {
        let a = create_account(
            &app,
            &owner,
            c,
            &format!("70{i:02}"),
            &format!("Vendor Expense {i:02}"),
            "expense",
        )
        .await;
        acct_ids.push(a["id"].as_str().unwrap().to_owned());
    }
    let cash = create_account(&app, &owner, c, "1000", "Operating Bank", "asset").await;
    let cash_id = cash["id"].as_str().unwrap();

    for i in 1..=7 {
        create_journal_entry(
            &app,
            &owner,
            c,
            &acct_ids[0],
            cash_id,
            &format!("2026-01-{i:02}"),
            Some(&format!("Vendor invoice batch {i}")),
        )
        .await;
    }

    // Default limit is 5 per type.
    let default_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "vendor" })).await);
    assert_eq!(default_res["results"]["accounts"].as_array().unwrap().len(), 5);
    assert_eq!(default_res["results"]["journal_entries"].as_array().unwrap().len(), 5);

    // Explicit lower limit.
    let two_res = TestApp::ok(
        app.run(&owner, c, "search.query", json!({ "q": "vendor", "limit_per_type": 2 }))
            .await,
    );
    assert_eq!(two_res["results"]["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(two_res["results"]["journal_entries"].as_array().unwrap().len(), 2);

    // Explicit max limit (20) caps 22 matching accounts at 20, while returning all 7 journal entries.
    let max_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "search.query",
            json!({ "q": "vendor", "limit_per_type": 20 }),
        )
        .await,
    );
    assert_eq!(max_res["results"]["accounts"].as_array().unwrap().len(), 20);
    assert_eq!(max_res["results"]["journal_entries"].as_array().unwrap().len(), 7);

    // Out-of-range limits and unknown fields are rejected as invalid_input.
    assert_eq!(
        code(
            app.run(&owner, c, "search.query", json!({ "q": "vendor", "limit_per_type": 0 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "search.query",
                json!({ "q": "vendor", "limit_per_type": 21 })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "search.query", json!({ "q": "vendor", "extra": true }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn results_are_company_isolated_by_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let c1 = app.company(&alice).await;
    let c2 = app.company(&alice).await;

    enable_segmentation(&app, &alice, c1).await;
    enable_segmentation(&app, &alice, c2).await;

    // Seed matching records of every type in both companies using the shared token "Atlas".
    let ct1 = TestApp::ok(
        app.run(
            &alice,
            c1,
            "contact.create",
            json!({ "name": "Atlas Supply C1", "contact_type": "vendor", "email": "ap@atlas-c1.test" }),
        )
        .await,
    )["contact"]
        .clone();
    let a1_cash = create_account(&app, &alice, c1, "1000", "Atlas Cash C1", "asset").await;
    let a1_rev = create_account(&app, &alice, c1, "4000", "Revenue C1", "revenue").await;
    let je1 = create_journal_entry(
        &app,
        &alice,
        c1,
        a1_cash["id"].as_str().unwrap(),
        a1_rev["id"].as_str().unwrap(),
        "2026-01-15",
        Some("Atlas memo C1"),
    )
    .await;
    let conn1 = TestApp::ok(
        app.run(
            &alice,
            c1,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [a1_cash["id"]] }),
        )
        .await,
    );
    let bt1_id = {
        let mut tx = app.store.begin(c1).await.unwrap();
        let out = visibooks_store::bank_transactions::insert_imported(
            &mut tx,
            c1,
            &visibooks_store::bank_transactions::NewImportedTransaction {
                connection_id: Uuid::parse_str(conn1["connection"]["id"].as_str().unwrap()).unwrap(),
                feed_account_id: Uuid::parse_str(conn1["connection"]["feed_accounts"][0]["id"].as_str().unwrap())
                    .unwrap(),
                external_id: "atlas-c1-1",
                posted_on: chrono::NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
                description: Some("Atlas Card Charge C1"),
                amount: visibooks_domain::Cents(-4_250),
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
        out.into_transaction().id
    };
    let st1 = create_segment_type(&app, &alice, c1, "Atlas Dimension C1", "atlas_dim", 0).await;
    let seg1 = create_segment(&app, &alice, c1, st1["id"].as_str().unwrap(), "Atlas Unit C1", "u1").await;
    let p1 = create_period(&app, &alice, c1, "Atlas Period C1", "2026-03-01", "2026-03-31").await;
    let inv1 = TestApp::ok(
        app.run(
            &alice,
            c1,
            "invoice.create",
            json!({
                "contact_id": ct1["id"],
                "invoice_number": "ATLAS-C1-001",
                "issue_date": "2026-03-10",
                "due_date": "2026-04-09",
                "notes": "Atlas retainer C1",
                "lines": [{ "description": "Retainer", "unit_price_cents": 50_000 }]
            }),
        )
        .await,
    )["invoice"]
        .clone();

    let ct2 = TestApp::ok(
        app.run(
            &alice,
            c2,
            "contact.create",
            json!({ "name": "Atlas Supply C2", "contact_type": "customer", "email": "ar@atlas-c2.test" }),
        )
        .await,
    )["contact"]
        .clone();
    let a2_cash = create_account(&app, &alice, c2, "1000", "Atlas Cash C2", "asset").await;
    let a2_rev = create_account(&app, &alice, c2, "4000", "Revenue C2", "revenue").await;
    let je2 = create_journal_entry(
        &app,
        &alice,
        c2,
        a2_cash["id"].as_str().unwrap(),
        a2_rev["id"].as_str().unwrap(),
        "2026-01-15",
        Some("Atlas memo C2"),
    )
    .await;
    let conn2 = TestApp::ok(
        app.run(
            &alice,
            c2,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [a2_cash["id"]] }),
        )
        .await,
    );
    let bt2_id = {
        let mut tx = app.store.begin(c2).await.unwrap();
        let out = visibooks_store::bank_transactions::insert_imported(
            &mut tx,
            c2,
            &visibooks_store::bank_transactions::NewImportedTransaction {
                connection_id: Uuid::parse_str(conn2["connection"]["id"].as_str().unwrap()).unwrap(),
                feed_account_id: Uuid::parse_str(conn2["connection"]["feed_accounts"][0]["id"].as_str().unwrap())
                    .unwrap(),
                external_id: "atlas-c2-1",
                posted_on: chrono::NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
                description: Some("Atlas Card Charge C2"),
                amount: visibooks_domain::Cents(-4_250),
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
        out.into_transaction().id
    };
    let st2 = create_segment_type(&app, &alice, c2, "Atlas Dimension C2", "atlas_dim", 0).await;
    let seg2 = create_segment(&app, &alice, c2, st2["id"].as_str().unwrap(), "Atlas Unit C2", "u2").await;
    let p2 = create_period(&app, &alice, c2, "Atlas Period C2", "2026-03-01", "2026-03-31").await;
    let inv2 = TestApp::ok(
        app.run(
            &alice,
            c2,
            "invoice.create",
            json!({
                "contact_id": ct2["id"],
                "invoice_number": "ATLAS-C2-001",
                "issue_date": "2026-03-10",
                "due_date": "2026-04-09",
                "notes": "Atlas retainer C2",
                "lines": [{ "description": "Retainer", "unit_price_cents": 50_000 }]
            }),
        )
        .await,
    )["invoice"]
        .clone();

    let r1 = TestApp::ok(app.run(&alice, c1, "search.query", json!({ "q": "atlas" })).await);
    assert_eq!(r1["results"]["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["contacts"][0]["id"], ct1["id"]);
    assert_eq!(r1["results"]["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["accounts"][0]["id"], a1_cash["id"]);
    assert_eq!(r1["results"]["invoices"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["invoices"][0]["id"], inv1["id"]);
    assert_eq!(r1["results"]["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["journal_entries"][0]["id"], je1["id"]);
    assert_eq!(r1["results"]["bank_transactions"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["bank_transactions"][0]["id"], bt1_id.to_string());
    assert_eq!(r1["results"]["segments"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["segments"][0]["id"], seg1["id"]);
    assert_eq!(r1["results"]["segment_types"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["segment_types"][0]["id"], st1["id"]);
    assert_eq!(r1["results"]["periods"].as_array().unwrap().len(), 1);
    assert_eq!(r1["results"]["periods"][0]["id"], p1["id"]);

    let r2 = TestApp::ok(app.run(&alice, c2, "search.query", json!({ "q": "atlas" })).await);
    assert_eq!(r2["results"]["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["contacts"][0]["id"], ct2["id"]);
    assert_eq!(r2["results"]["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["accounts"][0]["id"], a2_cash["id"]);
    assert_eq!(r2["results"]["invoices"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["invoices"][0]["id"], inv2["id"]);
    assert_eq!(r2["results"]["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["journal_entries"][0]["id"], je2["id"]);
    assert_eq!(r2["results"]["bank_transactions"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["bank_transactions"][0]["id"], bt2_id.to_string());
    assert_eq!(r2["results"]["segments"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["segments"][0]["id"], seg2["id"]);
    assert_eq!(r2["results"]["segment_types"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["segment_types"][0]["id"], st2["id"]);
    assert_eq!(r2["results"]["periods"].as_array().unwrap().len(), 1);
    assert_eq!(r2["results"]["periods"][0]["id"], p2["id"]);

    // Unscoped transaction sees zero rows under forced RLS.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let empty_res = visibooks_store::search::query_all(&mut unscoped, "atlas", 5)
        .await
        .unwrap();
    assert!(empty_res.is_empty());
}

#[tokio::test]
async fn permissions_agents_and_mcp_exposure() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c = app.company(&owner).await;
    let other = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let acct = create_account(&app, &owner, c, "1050", "Treasury Checking", "asset").await;

    // Viewer can search; stranger gets not_found.
    let viewer_res = TestApp::ok(app.run(&viewer, c, "search.query", json!({ "q": "treasury" })).await);
    assert_eq!(viewer_res["results"]["accounts"][0]["id"], acct["id"]);
    assert_eq!(
        code(app.run(&stranger, c, "search.query", json!({ "q": "treasury" })).await),
        "not_found"
    );

    // Agent with Read scope can search its company (not another company); agent without Read is forbidden.
    let (read_agent, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (prepare_only, _) = app.agent(c, &owner, &[Permission::Prepare]).await;

    let agent_res = TestApp::ok(
        app.run(&read_agent, c, "search.query", json!({ "q": "treasury" }))
            .await,
    );
    assert_eq!(agent_res["results"]["accounts"][0]["id"], acct["id"]);
    assert_eq!(
        code(
            app.run(&read_agent, other, "search.query", json!({ "q": "treasury" }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&prepare_only, c, "search.query", json!({ "q": "treasury" }))
                .await
        ),
        "forbidden"
    );

    // MCP exposes `search_query` as read-only and executes it.
    let list_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let list_res = visibooks_server::router(app.state.clone())
        .oneshot(list_req)
        .await
        .unwrap();
    let list_body: Value = serde_json::from_slice(&list_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let tool = list_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "search_query")
        .expect("search_query tool should be listed for read-scoped agents");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "search_query",
                    "arguments": { "q": "treasury" }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let call_res = visibooks_server::router(app.state.clone())
        .oneshot(call_req)
        .await
        .unwrap();
    let call_body: Value = serde_json::from_slice(&call_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        call_body["result"]["structuredContent"]["results"]["accounts"][0]["id"],
        acct["id"]
    );

    // Read command never appends events.
    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "treasury" })).await);
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
}

#[tokio::test]
async fn search_contacts_by_name_or_email_never_tax_id_with_escaping_and_cap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let alpha = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "Acme Logistics",
                "contact_type": "vendor",
                "email": "billing@acmelogistics.test",
                "tax_id": "99-8877665",
            }),
        )
        .await,
    )["contact"]
        .clone();

    let beta = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "Beacon Studio",
                "contact_type": "customer",
                "email": "acme-partner@beacon.test",
                "tax_id": "12-3456789",
            }),
        )
        .await,
    )["contact"]
        .clone();

    let pct_contact = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "100% Natural Goods",
                "contact_type": "both",
            }),
        )
        .await,
    )["contact"]
        .clone();
    let _non_pct = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "1000 Natural Goods",
                "contact_type": "vendor",
            }),
        )
        .await,
    );

    // Case-insensitive match across name and email, ordered case-insensitively by name ASC.
    let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "ACME" })).await);
    let hits = res["results"]["contacts"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(
        hits[0],
        json!({
            "type": "contact",
            "id": alpha["id"],
            "label": "Acme Logistics",
            "sublabel": "vendor",
        })
    );
    assert_eq!(
        hits[1],
        json!({
            "type": "contact",
            "id": beta["id"],
            "label": "Beacon Studio",
            "sublabel": "customer",
        })
    );

    // tax_id MUST NEVER match search.query (neither full value nor substring).
    for secret in ["99-8877665", "8877", "12-3456789", "3456"] {
        let tax_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": secret })).await);
        assert_eq!(
            tax_res["results"]["contacts"].as_array().unwrap().len(),
            0,
            "tax_id fragment {secret:?} must never match contacts"
        );
    }

    // LIKE wildcard escaping works literally on contact names.
    let pct_res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "100%" })).await);
    let pct_hits = pct_res["results"]["contacts"].as_array().unwrap();
    assert_eq!(pct_hits.len(), 1);
    assert_eq!(pct_hits[0]["id"], pct_contact["id"]);

    // Per-type cap defaults to 5 and honors limit_per_type.
    for i in 1..=7 {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({
                    "name": format!("CapVendor {i:02}"),
                    "contact_type": "vendor",
                }),
            )
            .await,
        );
    }
    let cap_default = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "capvendor" })).await);
    assert_eq!(cap_default["results"]["contacts"].as_array().unwrap().len(), 5);
    let cap_two = TestApp::ok(
        app.run(
            &owner,
            c,
            "search.query",
            json!({ "q": "capvendor", "limit_per_type": 2 }),
        )
        .await,
    );
    assert_eq!(cap_two["results"]["contacts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn search_bank_transactions_by_description_memo_and_amount_with_escaping_and_cap() {
    use chrono::NaiveDate;
    use visibooks_domain::Cents;
    use visibooks_store::bank_transactions::{self, NewImportedTransaction};

    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let bank = create_account(&app, &owner, c, "1010", "Checking", "asset").await;
    let conn = TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank["id"]] }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let insert_bt = |ext: &str, date: &str, amount_cents: i64, desc: Option<&str>, memo: Option<&str>| {
        let store = app.store.clone();
        let now = app.now();
        let ext = ext.to_owned();
        let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let desc = desc.map(str::to_owned);
        let memo = memo.map(str::to_owned);
        async move {
            let mut tx = store.begin(c).await.unwrap();
            let out = bank_transactions::insert_imported(
                &mut tx,
                c,
                &NewImportedTransaction {
                    connection_id: conn_id,
                    feed_account_id: feed_id,
                    external_id: &ext,
                    posted_on: date,
                    description: desc.as_deref(),
                    amount: Cents(amount_cents),
                    currency: "USD",
                    raw_payload: &json!({}),
                    memo: memo.as_deref(),
                    contact_id: None,
                    batch_ref: None,
                },
                now,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            out.into_transaction().id
        }
    };

    let long_desc = "Bluebottle Specialty Coffee Roasters Downtown Enterprise Catering Order";
    assert!(long_desc.chars().count() > 60);
    let bt_outflow = insert_bt("bt-1", "2026-02-10", -4_599, Some(long_desc), Some("Team coffee")).await;
    let bt_inflow = insert_bt("bt-2", "2026-02-15", 4_599, None, Some("Refund for coffee order")).await;
    let bt_big = insert_bt("bt-3", "2026-02-20", -125_000, Some("Office_Rent 50%"), None).await;
    let _bt_other = insert_bt("bt-4", "2026-02-21", -12_500, Some("OfficeXRent 500"), None).await;

    // 1. Description + memo search (case-insensitive, newest posted_on first, 60-char truncation, memo fallback).
    let coffee = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "COFFEE" })).await);
    let coffee_hits = coffee["results"]["bank_transactions"].as_array().unwrap();
    assert_eq!(coffee_hits.len(), 2);
    assert_eq!(
        coffee_hits[0],
        json!({
            "type": "bank_transaction",
            "id": bt_inflow.to_string(),
            "label": "Refund for coffee order",
            "sublabel": "2026-02-15 · $45.99",
        })
    );
    let expected_trunc = format!("{}...", long_desc.chars().take(57).collect::<String>());
    assert_eq!(
        coffee_hits[1],
        json!({
            "type": "bank_transaction",
            "id": bt_outflow.to_string(),
            "label": expected_trunc,
            "sublabel": "2026-02-10 · -$45.99",
        })
    );

    // 2. Amount search: unsigned matches both +$45.99 and -$45.99; signed matches exact sign only.
    let unsigned_amt = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "45.99" })).await);
    let u_ids: Vec<&str> = unsigned_amt["results"]["bank_transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(u_ids, vec![bt_inflow.to_string(), bt_outflow.to_string()]);

    let neg_amt = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "-$45.99" })).await);
    let neg_hits = neg_amt["results"]["bank_transactions"].as_array().unwrap();
    assert_eq!(neg_hits.len(), 1);
    assert_eq!(neg_hits[0]["id"], bt_outflow.to_string());

    let pos_amt = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "+45.99" })).await);
    let pos_hits = pos_amt["results"]["bank_transactions"].as_array().unwrap();
    assert_eq!(pos_hits.len(), 1);
    assert_eq!(pos_hits[0]["id"], bt_inflow.to_string());

    // Currency symbol + comma formatting + integer dollars all work.
    for q in ["$1,250.00", "1250", "-1250.00"] {
        let res = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": q })).await);
        let hits = res["results"]["bank_transactions"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "query {q:?} should hit bt_big");
        assert_eq!(hits[0]["id"], bt_big.to_string());
    }

    // 3. LIKE wildcards (`%`, `_`) are escaped and match literally.
    let wild = TestApp::ok(
        app.run(&owner, c, "search.query", json!({ "q": "office_rent 50%" }))
            .await,
    );
    let wild_hits = wild["results"]["bank_transactions"].as_array().unwrap();
    assert_eq!(wild_hits.len(), 1);
    assert_eq!(wild_hits[0]["id"], bt_big.to_string());

    // 4. Per-type cap defaults to 5 and honors limit_per_type.
    for i in 1..=7 {
        insert_bt(
            &format!("cap-{i}"),
            &format!("2026-03-{i:02}"),
            -1_000,
            Some(&format!("CapTxn {i:02}")),
            None,
        )
        .await;
    }
    let cap_default = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "captxn" })).await);
    assert_eq!(cap_default["results"]["bank_transactions"].as_array().unwrap().len(), 5);
    let cap_two = TestApp::ok(
        app.run(&owner, c, "search.query", json!({ "q": "captxn", "limit_per_type": 2 }))
            .await,
    );
    assert_eq!(cap_two["results"]["bank_transactions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn search_invoices_by_number_notes_or_contact_name_with_draft_label_escaping_and_cap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let northstar = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Northstar Builders", "contact_type": "customer" }),
        )
        .await,
    )["contact"]
        .clone();
    let plain = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Plain Client", "contact_type": "customer" }),
        )
        .await,
    )["contact"]
        .clone();

    // 1. Matches by invoice_number.
    let inv_by_num = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": plain["id"],
                "invoice_number": "INV-SOLAR-101",
                "issue_date": "2026-01-15",
                "due_date": "2026-02-14",
                "lines": [{ "description": "Consulting", "unit_price_cents": 25_000 }]
            }),
        )
        .await,
    )["invoice"]
        .clone();

    // 2. Unnumbered draft matches by notes -> label falls back to "Draft", sublabel is contact name.
    let inv_draft_notes = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": plain["id"],
                "issue_date": "2026-02-10",
                "due_date": "2026-03-12",
                "notes": "Phase 2 solar installation deposit",
                "lines": [{ "description": "Deposit", "unit_price_cents": 10_000 }]
            }),
        )
        .await,
    )["invoice"]
        .clone();

    // 3. Matches by contact name + LIKE wildcard literal test.
    let inv_by_contact = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": northstar["id"],
                "invoice_number": "INV-50%_DISC",
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Framing", "unit_price_cents": 80_000 }]
            }),
        )
        .await,
    )["invoice"]
        .clone();
    let _inv_non_wild = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": plain["id"],
                "invoice_number": "INV-500XDISC",
                "issue_date": "2026-03-06",
                "due_date": "2026-04-05",
                "lines": [{ "description": "Other", "unit_price_cents": 1_000 }]
            }),
        )
        .await,
    );

    // Search "SOLAR" hits both inv_draft_notes (newer issue_date) and inv_by_num (older).
    let solar = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "SOLAR" })).await);
    let hits = solar["results"]["invoices"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(
        hits[0],
        json!({
            "type": "invoice",
            "id": inv_draft_notes["id"],
            "label": "Draft",
            "sublabel": "Plain Client",
        })
    );
    assert_eq!(
        hits[1],
        json!({
            "type": "invoice",
            "id": inv_by_num["id"],
            "label": "INV-SOLAR-101",
            "sublabel": "Plain Client",
        })
    );

    // Search by contact name hits inv_by_contact.
    let by_contact = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "northstar" })).await);
    let c_hits = by_contact["results"]["invoices"].as_array().unwrap();
    assert_eq!(c_hits.len(), 1);
    assert_eq!(
        c_hits[0],
        json!({
            "type": "invoice",
            "id": inv_by_contact["id"],
            "label": "INV-50%_DISC",
            "sublabel": "Northstar Builders",
        })
    );

    // Escaped LIKE wildcards (`%`, `_`) match literally.
    let wild = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "50%_" })).await);
    let w_hits = wild["results"]["invoices"].as_array().unwrap();
    assert_eq!(w_hits.len(), 1);
    assert_eq!(w_hits[0]["id"], inv_by_contact["id"]);

    // Per-type cap defaults to 5 and honors limit_per_type.
    for i in 1..=7 {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": plain["id"],
                    "invoice_number": format!("CAPINV-{i:02}"),
                    "issue_date": format!("2026-04-{i:02}"),
                    "due_date": "2026-05-01",
                    "lines": [{ "description": "Line", "unit_price_cents": 5_000 }]
                }),
            )
            .await,
        );
    }
    let cap_default = TestApp::ok(app.run(&owner, c, "search.query", json!({ "q": "capinv" })).await);
    assert_eq!(cap_default["results"]["invoices"].as_array().unwrap().len(), 5);
    let cap_two = TestApp::ok(
        app.run(&owner, c, "search.query", json!({ "q": "capinv", "limit_per_type": 2 }))
            .await,
    );
    assert_eq!(cap_two["results"]["invoices"].as_array().unwrap().len(), 2);
}

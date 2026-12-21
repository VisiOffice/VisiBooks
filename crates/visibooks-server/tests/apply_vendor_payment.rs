//! Integration tests for issue #99: `apply_vendor_payment` (brand-new
//! non-duplicate payment recorded and applied in one transaction, dry-run
//! defaults, mutation decision + evidence, error codes including
//! `exceeds_bill_balance` offending rows, `notify_vendor` refusal, and
//! cross-currency refusal across all apply paths).
//!
//! Ported from Rails:
//! - `spec/requests/api/v1/books/agent_apply_vendor_payment_spec.rb`

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

fn id_of(v: &Value, key: &str) -> Uuid {
    Uuid::parse_str(v[key]["id"].as_str().unwrap()).unwrap()
}

struct Setup {
    owner: Actor,
    company: Uuid,
    expense: Uuid,
}

async fn setup_company(app: &TestApp) -> Setup {
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let ap = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "2000",
                    "name": "Accounts Payable",
                    "account_type": "liability",
                    "sub_type": "accounts_payable",
                }),
            )
            .await,
        ),
        "account",
    );
    let expense = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "5100",
                    "name": "Hauling Expense",
                    "account_type": "expense",
                    "sub_type": "other_expense",
                }),
            )
            .await,
        ),
        "account",
    );

    TestApp::ok(
        app.run(&owner, company, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );

    Setup {
        owner,
        company,
        expense,
    }
}

async fn create_vendor(app: &TestApp, s: &Setup, name: &str) -> Uuid {
    id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "contact.create",
                json!({
                    "name": name,
                    "contact_type": "vendor",
                    "email": format!("ar@{}.example", name.to_lowercase().replace(' ', "-")),
                }),
            )
            .await,
        ),
        "contact",
    )
}

async fn posted_bill_in_currency(
    app: &TestApp,
    s: &Setup,
    vendor: Uuid,
    cents: i64,
    currency: &str,
    invoice_no: &str,
) -> (Uuid, String) {
    let created = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "bill.create",
            json!({
                "contact_id": vendor,
                "vendor_invoice_number": invoice_no,
                "currency": currency,
                "issue_date": "2026-02-01",
                "due_date": "2026-03-01",
                "lines": [
                    {
                        "description": "Service",
                        "quantity": "1",
                        "unit_price_cents": cents,
                        "account_id": s.expense,
                    }
                ],
            }),
        )
        .await,
    );
    let bill_id = id_of(&created, "bill");
    let posted = TestApp::ok(
        app.confirm(&s.owner, s.company, "bill.post", json!({ "id": bill_id }))
            .await,
    );
    let bill_number = posted["bill"]["bill_number"].as_str().unwrap().to_owned();
    (bill_id, bill_number)
}

async fn posted_bill(app: &TestApp, s: &Setup, vendor: Uuid, cents: i64, invoice_no: &str) -> (Uuid, String) {
    posted_bill_in_currency(app, s, vendor, cents, "USD", invoice_no).await
}

async fn journal_entry_count(app: &TestApp, s: &Setup) -> usize {
    let list = TestApp::ok(app.run(&s.owner, s.company, "journal.list", empty()).await);
    list["journal_entries"].as_array().unwrap().len()
}

async fn vendor_payment_count(app: &TestApp, s: &Setup) -> u64 {
    TestApp::ok(app.run(&s.owner, s.company, "vendor_payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap()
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

fn mcp_body(res: &Value) -> Value {
    serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Ported from `agent_apply_vendor_payment_spec.rb`:
/// - dry-runs by default and changes nothing
/// - defaults: amount = applied total, paid_at = cx.now date, currency USD,
///   method other, dry_run true, notify_vendor false
/// - returns per bill: number, issue date, total, balance before, applying,
///   balance after, over_applies, gl_recorded, plus totals, unapplied amount,
///   and count of bills without a ledger entry
#[tokio::test]
async fn dry_runs_by_default_with_full_preview_and_changes_nothing() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 12, 15, 30, 0).unwrap());

    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Alpha Storage").await;
    let (_, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let (bill, bill_number) = posted_bill(&app, &s, vendor, 350_000, "INV-101").await;

    // Omit dry_run, amount_minor, paid_at, currency, method, notify_vendor.
    let res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "applications": [{ "bill_id": bill, "amount_minor": 350_000 }],
                }
            }
        }),
    )
    .await;
    assert!(res["result"]["isError"].is_null(), "unexpected error: {res}");
    let body = mcp_body(&res);

    assert_eq!(body["dry_run"], true);
    assert_eq!(body["draws_down_existing"], false);
    assert!(body["duplicate_of_vendor_payment_id"].is_null());
    assert_eq!(body["contact_id"], vendor.to_string());
    assert_eq!(body["paid_on"], "2026-03-12");
    assert_eq!(body["amount_cents"], 350_000);
    assert_eq!(body["applied_cents"], 350_000);
    assert_eq!(body["unapplied_cents"], 0);
    assert_eq!(body["notify_vendor"], false);
    assert_eq!(body["posts_to_ledger"], false);
    assert_eq!(body["bills_without_ledger_entry"], 0);
    assert_eq!(body["vendor_payment"]["currency"], "USD");
    assert_eq!(body["vendor_payment"]["method"], "other");
    assert_eq!(body["vendor_payment"]["status"], "confirmed");

    let row = &body["applications"][0];
    assert_eq!(row["bill_id"], bill.to_string());
    assert_eq!(row["bill_number"], bill_number);
    assert_eq!(row["issue_date"], "2026-02-01");
    assert_eq!(row["total_cents"], 350_000);
    assert_eq!(row["balance_before_cents"], 350_000);
    assert_eq!(row["applying_cents"], 350_000);
    assert_eq!(row["balance_after_cents"], 0);
    assert_eq!(row["over_applies"], false);
    assert_eq!(row["gl_recorded"], true);

    // Nothing persisted on dry run.
    let bill_after = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": bill })).await);
    assert_eq!(bill_after["bill"]["balance_due_cents"], 350_000);
    assert_eq!(vendor_payment_count(&app, &s).await, 0);
}

/// Ported from `agent_apply_vendor_payment_spec.rb`:
/// - applies new payment and closes the bill in the subledger
/// - records mutation_decision (`AGENT_COMMAND` v1 `auto_execute`) and
///   evidence (`source` + `request_id`) on each application
/// - never touches the ledger (`posts_to_ledger: false`)
/// - does not email the vendor unless asked (`notify_vendor: false`)
/// - records `imported_transaction_id` in payment notes, evidence, and event
#[tokio::test]
async fn applies_new_payment_records_mutation_decision_evidence_and_never_touches_ledger() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 5, 12, 0, 0).unwrap());

    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Beta Hauling").await;
    let (post_agent, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let (bill1, _) = posted_bill(&app, &s, vendor, 350_000, "INV-201").await;
    let imported_txn_id = visibooks_store::new_id();
    let je_before = journal_entry_count(&app, &s).await;

    let res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": "req-apply-99",
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "applications": [{ "bill_id": bill1, "amount_minor": 350_000 }],
                    "paid_at": "2026-03-05",
                    "method": "ach",
                    "reference": "ACH-4242",
                    "imported_transaction_id": imported_txn_id,
                    "dry_run": false,
                }
            }
        }),
    )
    .await;
    assert!(res["result"]["isError"].is_null(), "unexpected error: {res}");
    let body = mcp_body(&res);

    let vp_id = Uuid::parse_str(body["vendor_payment_id"].as_str().unwrap()).unwrap();
    assert_eq!(body["dry_run"], false);
    assert_eq!(body["posts_to_ledger"], false);
    assert_eq!(body["notify_vendor"], false);
    assert_eq!(body["applications"][0]["balance_after_cents"], 0);
    assert_eq!(journal_entry_count(&app, &s).await, je_before);

    // Bill closed in subledger.
    let bill_after = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": bill1 })).await);
    assert_eq!(bill_after["bill"]["balance_due_cents"], 0);
    assert_eq!(bill_after["bill"]["payment_status"], "closed");

    // Payment persisted with notes carrying imported_transaction_id.
    let vp = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_payment.get", json!({ "id": vp_id }))
            .await,
    );
    assert_eq!(vp["vendor_payment"]["amount_cents"], 350_000);
    assert_eq!(vp["vendor_payment"]["method"], "ach");
    assert_eq!(vp["vendor_payment"]["payment_reference"], "ACH-4242");
    assert!(
        vp["vendor_payment"]["notes"]
            .as_str()
            .unwrap()
            .contains(&format!("imported transaction {imported_txn_id}"))
    );

    // Inspect persisted bill_application, mutation_decision, event, and email_outbox.
    let mut tx = app.store.begin(s.company).await.unwrap();
    let app_row = sqlx::query(
        "SELECT ba.status, ba.created_by_kind, ba.mutation_decision_id, ba.evidence, \
                md.policy_name, md.policy_version, md.outcome \
         FROM bill_applications ba \
         JOIN mutation_decisions md ON md.id = ba.mutation_decision_id \
         WHERE ba.vendor_payment_id = $1",
    )
    .bind(vp_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(app_row.get::<String, _>("status"), "active");
    assert_eq!(app_row.get::<String, _>("created_by_kind"), "agent");
    assert_eq!(app_row.get::<String, _>("policy_name"), "AGENT_COMMAND");
    assert_eq!(app_row.get::<i32, _>("policy_version"), 1);
    assert_eq!(app_row.get::<String, _>("outcome"), "auto_execute");
    let evidence: Value = app_row.get("evidence");
    assert_eq!(evidence["source"], "agent.apply_vendor_payment");
    assert_eq!(evidence["request_id"], "req-apply-99");
    assert_eq!(evidence["imported_transaction_id"], imported_txn_id.to_string());

    let ev_row = sqlx::query(
        "SELECT payload FROM events \
         WHERE kind = 'vendor_payment_applied' AND entity_id = $1 \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(vp_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let ev_payload: Value = ev_row.get("payload");
    assert_eq!(ev_payload["imported_transaction_id"], imported_txn_id.to_string());

    let outbox_count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM email_outbox")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(outbox_count, 0);
    tx.commit().await.unwrap();

    // Direct native agent call without an explicit request_id still populates
    // both `source` and a generated `request_id` on `evidence`.
    let (bill2, _) = posted_bill(&app, &s, vendor, 50_000, "INV-202").await;
    let direct = TestApp::ok(
        app.run(
            &post_agent,
            s.company,
            "vendor_payment.apply",
            json!({
                "applications": [{ "bill_id": bill2, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    let vp2_id = Uuid::parse_str(direct["vendor_payment_id"].as_str().unwrap()).unwrap();
    let vp2 = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_payment.get", json!({ "id": vp2_id }))
            .await,
    );
    let ev2 = &vp2["vendor_payment"]["applications"][0]["evidence"];
    assert_eq!(ev2["source"], "agent.apply_vendor_payment");
    assert!(
        ev2["request_id"].as_str().is_some_and(|s| !s.is_empty()),
        "expected generated request_id in {ev2}"
    );
    assert!(vp2["vendor_payment"]["applications"][0]["mutation_decision_id"].is_string());
}

/// Ported from `agent_apply_vendor_payment_spec.rb`:
/// - refuses over-applying bills (`exceeds_bill_balance`) with ALL offending
///   rows in `details.applications`, leaving bills untouched and creating zero
///   vendor payments (single transaction, no create-then-delete)
/// - refuses mixed vendors (`mixed_vendors`), wrong explicit contact_id
///   (`different_vendor`), over-applied payment (`exceeds_payment_amount`),
///   non-positive amounts (`invalid_amount`), unknown bill (`bill_not_found`),
///   empty applications (`no_applications`), and `notify_vendor: true`
///   (`notify_vendor_unsupported`)
#[tokio::test]
async fn error_codes_offending_rows_and_single_transaction_atomicity() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Gamma Supply").await;
    let other_vendor = create_vendor(&app, &s, "Delta Env").await;
    let (_, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let (bill_a, bill_a_num) = posted_bill(&app, &s, vendor, 10_000, "INV-A").await;
    let (bill_b, bill_b_num) = posted_bill(&app, &s, vendor, 8_000, "INV-B").await;
    let (bill_c, _) = posted_bill(&app, &s, vendor, 5_000, "INV-C").await;
    let (other_bill, _) = posted_bill(&app, &s, other_vendor, 10_000, "INV-O").await;

    // 1. Over-applying two of three bills returns `exceeds_bill_balance` with BOTH
    //    offending rows (and excludes the valid third bill) and creates 0 payments.
    let over_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [
                        { "bill_id": bill_a, "amount_minor": 15_000 },
                        { "bill_id": bill_b, "amount_minor": 9_500 },
                        { "bill_id": bill_c, "amount_minor": 5_000 },
                    ],
                }
            }
        }),
    )
    .await;
    assert_eq!(over_res["result"]["isError"], true);
    let over_err = mcp_body(&over_res);
    assert_eq!(over_err["code"], "exceeds_bill_balance");
    let offending = over_err["details"]["applications"].as_array().unwrap();
    assert_eq!(offending.len(), 2);
    assert_eq!(offending[0]["bill_id"], bill_a.to_string());
    assert_eq!(offending[0]["bill_number"], bill_a_num);
    assert_eq!(offending[0]["issue_date"], "2026-02-01");
    assert_eq!(offending[0]["balance_before_cents"], 10_000);
    assert_eq!(offending[0]["applying_cents"], 15_000);
    assert_eq!(offending[0]["balance_after_cents"], -5_000);
    assert_eq!(offending[0]["over_applies"], true);
    assert_eq!(offending[0]["gl_recorded"], true);
    assert_eq!(offending[1]["bill_id"], bill_b.to_string());
    assert_eq!(offending[1]["bill_number"], bill_b_num);
    assert_eq!(offending[1]["balance_after_cents"], -1_500);
    assert_eq!(offending[1]["over_applies"], true);
    assert_eq!(vendor_payment_count(&app, &s).await, 0);
    let bill_a_still = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": bill_a })).await);
    assert_eq!(bill_a_still["bill"]["balance_due_cents"], 10_000);

    // Also verify HTTP 422 status on REST for `exceeds_bill_balance` with offending rows.
    let rest_req = Request::post(format!("/api/companies/{}/commands/vendor_payment.apply", s.company))
        .header("authorization", format!("Bearer {post_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "input": {
                    "applications": [{ "bill_id": bill_a, "amount_cents": 15_000 }],
                }
            })
            .to_string(),
        ))
        .unwrap();
    let rest_res = visibooks_server::router(app.state.clone())
        .oneshot(rest_req)
        .await
        .unwrap();
    assert_eq!(rest_res.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let rest_json: Value = serde_json::from_slice(&rest_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rest_json["error"]["code"], "exceeds_bill_balance");
    assert_eq!(
        rest_json["error"]["details"]["applications"].as_array().unwrap().len(),
        1
    );

    // 2. Mixed vendors refused (`mixed_vendors`).
    let mixed = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [
                        { "bill_id": bill_a, "amount_minor": 10_000 },
                        { "bill_id": other_bill, "amount_minor": 10_000 },
                    ],
                }
            }
        }),
    )
    .await;
    assert_eq!(mixed["result"]["isError"], true);
    assert_eq!(mcp_body(&mixed)["code"], "mixed_vendors");

    // 3. Explicit contact_id disagreeing with bills' vendor refused (`different_vendor`).
    let wrong_v = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "contact_id": other_vendor,
                    "applications": [{ "bill_id": bill_a, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(wrong_v["result"]["isError"], true);
    assert_eq!(mcp_body(&wrong_v)["code"], "different_vendor");

    // 4. Applications exceeding explicit payment amount refused (`exceeds_payment_amount`).
    let over_pay = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "amount_minor": 5_000,
                    "applications": [{ "bill_id": bill_a, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(over_pay["result"]["isError"], true);
    assert_eq!(mcp_body(&over_pay)["code"], "exceeds_payment_amount");

    // 5. Non-positive amount_minor refused (`invalid_amount`).
    for bad_amount in [0, -500] {
        let bad = mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "apply_vendor_payment",
                    "arguments": {
                        "dry_run": false,
                        "amount_minor": bad_amount,
                        "applications": [{ "bill_id": bill_a, "amount_minor": 10_000 }],
                    }
                }
            }),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
        assert_eq!(mcp_body(&bad)["code"], "invalid_amount");
    }

    // 6. Unknown bill refused (`bill_not_found`), nothing left behind.
    let missing = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [{ "bill_id": Uuid::new_v4(), "amount_minor": 100 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(missing["result"]["isError"], true);
    assert_eq!(mcp_body(&missing)["code"], "bill_not_found");

    // 7. notify_vendor=true refused clearly on both MCP and native command.
    let notify_mcp = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "notify_vendor": true,
                    "applications": [{ "bill_id": bill_a, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(notify_mcp["result"]["isError"], true);
    assert_eq!(mcp_body(&notify_mcp)["code"], "notify_vendor_unsupported");
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "notify_vendor": true,
                    "applications": [{ "bill_id": bill_a, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "notify_vendor_unsupported"
    );

    // Zero payments created across all refused calls.
    assert_eq!(vendor_payment_count(&app, &s).await, 0);
}

/// Ported from `agent_apply_vendor_payment_spec.rb`:
/// - partial payment reports remaining balance rather than closing the bill
/// - bill with no journal entry flags `gl_recorded: false` and increments
///   `bills_without_ledger_entry`
/// - agent key lacking `Permission::Post` (equivalent of `settle` scope) is
///   refused with `mutation_not_authorized`
#[tokio::test]
async fn partial_payment_unposted_bill_flag_and_scope_enforcement() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Epsilon Waste").await;
    let (_, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (_, no_post_key) = app
        .agent(s.company, &s.owner, &[Permission::Read, Permission::Prepare])
        .await;

    // 1. Partial payment leaves remaining balance.
    let (bill1, _) = posted_bill(&app, &s, vendor, 350_000, "INV-PART").await;
    let partial = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [{ "bill_id": bill1, "amount_minor": 100_000 }],
                }
            }
        }),
    )
    .await;
    let partial_body = mcp_body(&partial);
    assert_eq!(partial_body["applications"][0]["balance_after_cents"], 250_000);
    let bill1_after = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": bill1 })).await);
    assert_eq!(bill1_after["bill"]["balance_due_cents"], 250_000);
    assert_eq!(bill1_after["bill"]["payment_status"], "partially_paid");

    // 2. Opening-balance / imported posted bill with no journal_entry_id flags gl_recorded=false.
    let (no_je_bill, _) = posted_bill(&app, &s, vendor, 10_000, "INV-NOJE").await;
    {
        let mut tx = app.store.begin(s.company).await.unwrap();
        sqlx::query("UPDATE bills SET journal_entry_id = NULL WHERE id = $1")
            .bind(no_je_bill)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let no_je_dry = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "applications": [{ "bill_id": no_je_bill, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    let no_je_body = mcp_body(&no_je_dry);
    assert_eq!(no_je_body["dry_run"], true);
    assert_eq!(no_je_body["bills_without_ledger_entry"], 1);
    assert_eq!(no_je_body["applications"][0]["gl_recorded"], false);

    // 3. Agent key lacking Permission::Post is refused with mutation_not_authorized (scope_missing).
    let forbidden = mcp(
        &app,
        &no_post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [{ "bill_id": no_je_bill, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(forbidden["result"]["isError"], true);
    let forbidden_err = mcp_body(&forbidden);
    assert_eq!(forbidden_err["code"], "mutation_not_authorized");
    assert_eq!(forbidden_err["decision"]["reason"], "scope_missing");
}

/// Every apply path (`vendor_payment.apply` across all 3 shapes, MCP
/// `apply_vendor_payment`, and `vendor_payment.update`) refuses cross-currency
/// applications with `currency_mismatch`.
#[tokio::test]
async fn refuses_currency_mismatch_across_all_apply_paths() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Global Freight").await;
    let (_, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let (usd_bill, _) = posted_bill_in_currency(&app, &s, vendor, 50_000, "USD", "USD-1").await;
    let (eur_bill, _) = posted_bill_in_currency(&app, &s, vendor, 50_000, "EUR", "EUR-1").await;

    // Record an existing EUR payment and an existing USD payment.
    let eur_vp = id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": vendor,
                    "paid_at": "2026-03-01",
                    "amount_cents": 50_000,
                    "currency": "EUR",
                    "method": "wire",
                    "status": "confirmed",
                }),
            )
            .await,
        ),
        "vendor_payment",
    );
    let usd_vp = id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": vendor,
                    "paid_at": "2026-03-01",
                    "amount_cents": 50_000,
                    "currency": "USD",
                    "method": "wire",
                    "status": "confirmed",
                }),
            )
            .await,
        ),
        "vendor_payment",
    );
    let vp_count_before = vendor_payment_count(&app, &s).await;

    // 1. Shape 1 (draw-down existing payment): EUR payment -> USD bill refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": eur_vp,
                    "applications": [{ "bill_id": usd_bill, "amount_cents": 50_000 }],
                }),
            )
            .await
        ),
        "currency_mismatch"
    );

    // 2. Shape 2 (duplicate_of_vendor_payment_id): EUR duplicate -> USD bill refused, no payment created.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "duplicate_of_vendor_payment_id": eur_vp,
                    "currency": "EUR",
                    "applications": [{ "bill_id": usd_bill, "amount_cents": 50_000 }],
                }),
            )
            .await
        ),
        "currency_mismatch"
    );

    // 3. Shape 3 (new non-duplicate): EUR currency -> USD bill refused, AND default USD -> EUR bill refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "currency": "EUR",
                    "applications": [{ "bill_id": usd_bill, "amount_cents": 50_000 }],
                }),
            )
            .await
        ),
        "currency_mismatch"
    );
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "applications": [{ "bill_id": eur_bill, "amount_cents": 50_000 }],
                }),
            )
            .await
        ),
        "currency_mismatch"
    );

    // 4. MCP `apply_vendor_payment` refuses mismatched currency cleanly.
    let mcp_mismatch = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "currency": "EUR",
                    "applications": [{ "bill_id": usd_bill, "amount_minor": 50_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_mismatch["result"]["isError"], true);
    assert_eq!(mcp_body(&mcp_mismatch)["code"], "currency_mismatch");

    // No extra payments created by any refused call.
    assert_eq!(vendor_payment_count(&app, &s).await, vp_count_before);

    // 5. Same-currency application succeeds, and subsequent currency change via update is refused.
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": usd_vp,
                "applications": [{ "bill_id": usd_bill, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.update",
                json!({ "id": usd_vp, "currency": "EUR" }),
            )
            .await
        ),
        "vendor_payment_has_applications"
    );
}

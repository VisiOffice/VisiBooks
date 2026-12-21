//! Integration tests for the 1099-NEC vendor payment report (`report.vendor_1099`,
//! issue #94).
//!
//! Covers:
//! - Accounts `is_1099_reportable` flag set on `account.create` and toggled via
//!   `account.update`.
//! - Card payment exclusion (IRS 1099-K rule).
//! - Voided vendor payment exclusion and voided/unapplied bill application
//!   exclusion.
//! - Conservative all-lines rule: bills count only when every line hits a
//!   1099-reportable account; mixed-account and non-reportable bills are
//!   excluded in full (not prorated) and listed in `excluded_bills` with their
//!   reason and non-reportable accounts.
//! - Payments spanning two calendar years (Dec 31 vs Jan 1 UTC boundary,
//!   partial payments across years, and a prior-year bill paid in the target
//!   year).
//! - Vendors not flagged `is_1099_eligible` are excluded completely.
//! - Archived 1099-eligible vendors still appear for historical tax reporting.
//! - Full tax IDs are never returned (masked via `mask_optional_tax_id`).
//! - Clock (`cx.now`) default year, input validation, zero events emitted,
//!   permissions, RLS isolation, and MCP exposure.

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
use visibooks_domain::vendor_1099::ALL_LINES_REPORTABLE_RULE;
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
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

async fn event_count(app: &TestApp, company: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM events")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    count
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    id_of(&v, "account")
}

async fn create_vendor(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    tax_id: Option<&str>,
    is_1099_eligible: bool,
) -> Uuid {
    let mut input = json!({
        "name": name,
        "contact_type": "vendor",
        "is_1099_eligible": is_1099_eligible,
    });
    if let Some(tid) = tax_id {
        input["tax_id"] = json!(tid);
    }
    let v = TestApp::ok(app.run(actor, company, "contact.create", input).await);
    id_of(&v, "contact")
}

async fn post_bill_with_lines(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    vendor: Uuid,
    issue_date: &str,
    due_date: &str,
    lines: Value,
) -> (Uuid, String) {
    let draft = TestApp::ok(
        app.run(
            actor,
            company,
            "bill.create",
            json!({
                "contact_id": vendor,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": lines,
            }),
        )
        .await,
    );
    let bill_id = id_of(&draft, "bill");
    let posted = TestApp::ok(app.confirm(actor, company, "bill.post", json!({ "id": bill_id })).await);
    let bill_number = posted["bill"]["bill_number"].as_str().unwrap().to_owned();
    (bill_id, bill_number)
}

#[allow(clippy::too_many_arguments)]
async fn record_and_apply_payment(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    vendor: Uuid,
    paid_at: &str,
    amount_cents: i64,
    method: &str,
    status: &str,
    applications: Value,
) -> (Uuid, Value) {
    let vp = TestApp::ok(
        app.run(
            actor,
            company,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": paid_at,
                "amount_cents": amount_cents,
                "method": method,
                "status": status,
            }),
        )
        .await,
    );
    let vp_id = id_of(&vp, "vendor_payment");
    let applied = TestApp::ok(
        app.run(
            actor,
            company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "applications": applications,
            }),
        )
        .await,
    );
    (vp_id, applied)
}

struct Company1099Fixture {
    company: Uuid,
    reportable_labor: Uuid,
    reportable_legal: Uuid,
    non_reportable_materials: Uuid,
}

async fn setup_company(app: &TestApp, owner: &Actor) -> Company1099Fixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2024-01-01").await;

    let ap = create_account(
        app,
        owner,
        company,
        json!({
            "name": "Accounts Payable",
            "number": "2000",
            "account_type": "liability",
            "sub_type": "accounts_payable",
        }),
    )
    .await;
    TestApp::ok(
        app.run(owner, company, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );

    let reportable_labor = create_account(
        app,
        owner,
        company,
        json!({
            "name": "Contractor Services",
            "number": "5100",
            "account_type": "expense",
            "sub_type": "professional_fees",
            "is_1099_reportable": true,
        }),
    )
    .await;

    // Created non-reportable, then toggled to reportable via account.update.
    let reportable_legal = create_account(
        app,
        owner,
        company,
        json!({
            "name": "Legal Fees",
            "number": "5110",
            "account_type": "expense",
            "sub_type": "professional_fees",
        }),
    )
    .await;
    let updated = TestApp::ok(
        app.run(
            owner,
            company,
            "account.update",
            json!({
                "id": reportable_legal,
                "is_1099_reportable": true,
            }),
        )
        .await,
    );
    assert_eq!(updated["account"]["is_1099_reportable"], true);

    let non_reportable_materials = create_account(
        app,
        owner,
        company,
        json!({
            "name": "Materials & Supplies",
            "number": "5200",
            "account_type": "expense",
            "sub_type": "other_expense",
            "is_1099_reportable": false,
        }),
    )
    .await;

    Company1099Fixture {
        company,
        reportable_labor,
        reportable_legal,
        non_reportable_materials,
    }
}

#[tokio::test]
async fn vendor_1099_fixture_card_void_mixed_two_years_and_ineligible() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;

    let acme = create_vendor(&app, &owner, fx.company, "Acme Contracting", Some("12-3456789"), true).await;
    let beta = create_vendor(&app, &owner, fx.company, "Beta Consulting", Some("9876"), true).await;
    let gamma = create_vendor(&app, &owner, fx.company, "Gamma Design", None, true).await;
    let ineligible = create_vendor(&app, &owner, fx.company, "Ineligible Corp", Some("55-1112222"), false).await;

    // 1. Reportable multi-line bill for Acme ($1,000 across two reportable accounts),
    //    paid by two confirmed non-card payments in 2025: ACH ($600) + Check ($400).
    //    Must sum to $1,000 and count as 1 bill.
    let (acme_bill_reportable, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-02-01",
        "2025-03-01",
        json!([
            { "account_id": fx.reportable_labor, "description": "Dev work", "quantity": "1", "unit_price_cents": 70_000 },
            { "account_id": fx.reportable_legal, "description": "Contract review", "quantity": "1", "unit_price_cents": 30_000 },
        ]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-02-15T14:00:00Z",
        60_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": acme_bill_reportable, "amount_cents": 60_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-03-01T09:00:00Z",
        40_000,
        "check",
        "confirmed",
        json!([{ "bill_id": acme_bill_reportable, "amount_cents": 40_000 }]),
    )
    .await;

    // 2. Card payment to Acme ($500) on a reportable bill -> EXCLUDED (IRS 1099-K rule).
    let (acme_bill_card, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-04-01",
        "2025-04-30",
        json!([{ "account_id": fx.reportable_labor, "description": "Card paid work", "quantity": "1", "unit_price_cents": 50_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-04-10T10:00:00Z",
        50_000,
        "card",
        "confirmed",
        json!([{ "bill_id": acme_bill_card, "amount_cents": 50_000 }]),
    )
    .await;

    // 3. Voided vendor payment to Acme ($750) -> EXCLUDED.
    let (acme_bill_void, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-05-01",
        "2025-05-31",
        json!([{ "account_id": fx.reportable_labor, "description": "Void payment bill", "quantity": "1", "unit_price_cents": 75_000 }]),
    )
    .await;
    let (void_vp_id, _) = record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-05-10T10:00:00Z",
        75_000,
        "wire",
        "confirmed",
        json!([{ "bill_id": acme_bill_void, "amount_cents": 75_000 }]),
    )
    .await;
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "vendor_payment.void",
            json!({ "id": void_vp_id, "reason": "duplicate wire" }),
        )
        .await,
    );

    // 4. Unapplied (voided) bill application on a confirmed ACH payment ($300) -> EXCLUDED.
    let (acme_bill_unapplied, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-06-01",
        "2025-06-30",
        json!([{ "account_id": fx.reportable_labor, "description": "Unapplied bill", "quantity": "1", "unit_price_cents": 30_000 }]),
    )
    .await;
    let (_, applied_res) = record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-06-05T10:00:00Z",
        30_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": acme_bill_unapplied, "amount_cents": 30_000 }]),
    )
    .await;
    let app_id: Uuid = applied_res["applications"][0]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "vendor_payment.unapply",
            json!({ "application_id": app_id, "reason": "applied to wrong bill" }),
        )
        .await,
    );

    // 5. Mixed-account bill for Acme ($400 reportable + $200 non-reportable = $600),
    //    paid by ACH in 2025 -> EXCLUDED in full (not prorated) and returned in excluded_bills.
    let (acme_bill_mixed, acme_bill_mixed_num) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-07-01",
        "2025-07-31",
        json!([
            { "account_id": fx.reportable_labor, "description": "Labor", "quantity": "1", "unit_price_cents": 40_000 },
            { "account_id": fx.non_reportable_materials, "description": "Parts", "quantity": "1", "unit_price_cents": 20_000 },
        ]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        acme,
        "2025-07-15T10:00:00Z",
        60_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": acme_bill_mixed, "amount_cents": 60_000 }]),
    )
    .await;

    // 6. All-non-reportable bill for Beta ($250) paid by ACH in 2025 -> EXCLUDED and listed.
    let (beta_bill_non_rep, beta_bill_non_rep_num) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        beta,
        "2025-08-01",
        "2025-08-31",
        json!([{ "account_id": fx.non_reportable_materials, "description": "Hardware", "quantity": "1", "unit_price_cents": 25_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        beta,
        "2025-08-10T10:00:00Z",
        25_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": beta_bill_non_rep, "amount_cents": 25_000 }]),
    )
    .await;

    // 7. Spanning two years:
    //    (a) Dec 2025 bill for Beta ($900, all reportable) paid $400 on 2025-12-31T23:59:59Z
    //        and $500 on 2026-01-01T00:00:00Z.
    //    (b) Dec 2024 bill for Gamma ($200, all reportable) paid in Jan 2025 -> counts in 2025.
    //        Then archive Gamma to verify archived eligible vendors are still reported.
    let (beta_bill_spanning, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        beta,
        "2025-12-15",
        "2026-01-15",
        json!([{ "account_id": fx.reportable_labor, "description": "Year-end consulting", "quantity": "1", "unit_price_cents": 90_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        beta,
        "2025-12-31T23:59:59Z",
        40_000,
        "cash",
        "confirmed",
        json!([{ "bill_id": beta_bill_spanning, "amount_cents": 40_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        beta,
        "2026-01-01T00:00:00Z",
        50_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": beta_bill_spanning, "amount_cents": 50_000 }]),
    )
    .await;

    let (gamma_bill_2024, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        gamma,
        "2024-12-20",
        "2025-01-20",
        json!([{ "account_id": fx.reportable_labor, "description": "Prior-year design", "quantity": "1", "unit_price_cents": 20_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        gamma,
        "2025-01-05T12:00:00Z",
        20_000,
        "other",
        "confirmed",
        json!([{ "bill_id": gamma_bill_2024, "amount_cents": 20_000 }]),
    )
    .await;
    TestApp::ok(
        app.run(&owner, fx.company, "contact.archive", json!({ "id": gamma }))
            .await,
    );

    // 8. Vendor not flagged 1099-eligible: paid $2,000 on a reportable bill -> EXCLUDED completely.
    let (inelig_bill, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        ineligible,
        "2025-03-01",
        "2025-03-31",
        json!([{ "account_id": fx.reportable_labor, "description": "Corp services", "quantity": "1", "unit_price_cents": 200_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        ineligible,
        "2025-03-15T12:00:00Z",
        200_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": inelig_bill, "amount_cents": 200_000 }]),
    )
    .await;

    // ── Check 2025 report ─────────────────────────────────────────────────────
    let events_before = event_count(&app, fx.company).await;
    let r2025 = TestApp::ok(
        app.run(&owner, fx.company, "report.vendor_1099", json!({ "year": 2025 }))
            .await,
    );
    // Read command emits no events.
    assert_eq!(event_count(&app, fx.company).await, events_before);

    assert_eq!(r2025["year"], 2025);
    assert_eq!(r2025["rule"], ALL_LINES_REPORTABLE_RULE);
    assert_eq!(r2025["grand_total"], 160_000); // Acme 100k + Beta 40k + Gamma 20k
    assert_eq!(r2025["total_bill_count"], 3);
    assert_eq!(r2025["excluded_total_cents"], 85_000); // Acme mixed 60k + Beta non-rep 25k

    let vendors = r2025["vendors"].as_array().unwrap();
    assert_eq!(vendors.len(), 3, "ineligible vendor must not appear");

    // Acme Contracting
    assert_eq!(vendors[0]["contact_id"], acme.to_string());
    assert_eq!(vendors[0]["contact_name"], "Acme Contracting");
    assert_eq!(vendors[0]["tax_id"], "****6789");
    assert_eq!(vendors[0]["box"], "NEC");
    assert_eq!(vendors[0]["total_cents"], 100_000);
    assert_eq!(vendors[0]["bill_count"], 1);
    assert_eq!(vendors[0]["excluded_bill_count"], 1);
    assert_eq!(vendors[0]["excluded_cents"], 60_000);

    // Beta Consulting
    assert_eq!(vendors[1]["contact_id"], beta.to_string());
    assert_eq!(vendors[1]["contact_name"], "Beta Consulting");
    assert_eq!(vendors[1]["tax_id"], "****");
    assert_eq!(vendors[1]["box"], "NEC");
    assert_eq!(vendors[1]["total_cents"], 40_000);
    assert_eq!(vendors[1]["bill_count"], 1);
    assert_eq!(vendors[1]["excluded_bill_count"], 1);
    assert_eq!(vendors[1]["excluded_cents"], 25_000);

    // Gamma Design (archived, no tax ID, 2024 bill paid in 2025)
    assert_eq!(vendors[2]["contact_id"], gamma.to_string());
    assert_eq!(vendors[2]["contact_name"], "Gamma Design");
    assert_eq!(vendors[2]["tax_id"], Value::Null);
    assert_eq!(vendors[2]["box"], "NEC");
    assert_eq!(vendors[2]["total_cents"], 20_000);
    assert_eq!(vendors[2]["bill_count"], 1);
    assert_eq!(vendors[2]["excluded_bill_count"], 0);
    assert_eq!(vendors[2]["excluded_cents"], 0);

    // Excluded bills listed with explicit reasons and offending accounts
    let excluded = r2025["excluded_bills"].as_array().unwrap();
    assert_eq!(excluded.len(), 2);

    assert_eq!(excluded[0]["bill_id"], acme_bill_mixed.to_string());
    assert_eq!(excluded[0]["bill_number"], acme_bill_mixed_num);
    assert_eq!(excluded[0]["contact_id"], acme.to_string());
    assert_eq!(excluded[0]["contact_name"], "Acme Contracting");
    assert_eq!(excluded[0]["applied_cents"], 60_000);
    assert_eq!(excluded[0]["reason_code"], "mixed_account_lines");
    assert!(
        excluded[0]["reason"].as_str().unwrap().contains("not prorated"),
        "expected conservative non-proration explanation, got {}",
        excluded[0]["reason"]
    );
    assert_eq!(excluded[0]["reportable_line_count"], 1);
    assert_eq!(excluded[0]["non_reportable_line_count"], 1);
    assert_eq!(excluded[0]["total_line_count"], 2);
    assert_eq!(
        excluded[0]["non_reportable_accounts"],
        json!([{
            "account_id": fx.non_reportable_materials,
            "account_number": "5200",
            "account_name": "Materials & Supplies",
        }])
    );

    assert_eq!(excluded[1]["bill_id"], beta_bill_non_rep.to_string());
    assert_eq!(excluded[1]["bill_number"], beta_bill_non_rep_num);
    assert_eq!(excluded[1]["contact_id"], beta.to_string());
    assert_eq!(excluded[1]["applied_cents"], 25_000);
    assert_eq!(excluded[1]["reason_code"], "no_reportable_lines");
    assert_eq!(excluded[1]["reportable_line_count"], 0);
    assert_eq!(excluded[1]["non_reportable_line_count"], 1);
    assert_eq!(excluded[1]["total_line_count"], 1);

    // Full tax IDs must NEVER appear anywhere in the serialized response.
    let raw_json = r2025.to_string();
    for forbidden in [
        "12-3456789",
        "3456789",
        "9876",
        "55-1112222",
        "1112222",
        "Ineligible Corp",
    ] {
        assert!(
            !raw_json.contains(forbidden),
            "1099 report leaked forbidden value {forbidden:?}: {raw_json}"
        );
    }

    // ── Check 2026 report (default year from cx.now = 2026-01-20) ─────────────
    let r2026 = TestApp::ok(app.run(&owner, fx.company, "report.vendor_1099", empty()).await);
    assert_eq!(r2026["year"], 2026);
    assert_eq!(r2026["grand_total"], 50_000); // Jan 1 2026 portion of Beta's spanning bill
    assert_eq!(r2026["total_bill_count"], 1);
    assert_eq!(r2026["excluded_bills"].as_array().unwrap().len(), 0);
    assert_eq!(r2026["excluded_total_cents"], 0);
    assert_eq!(r2026["vendors"][0]["total_cents"], 0); // Acme
    assert_eq!(r2026["vendors"][1]["total_cents"], 50_000); // Beta
    assert_eq!(r2026["vendors"][1]["bill_count"], 1);
    assert_eq!(r2026["vendors"][2]["total_cents"], 0); // Gamma

    // ── Check 2024 report (Gamma's 2024 bill was paid in 2025, so 2024 is 0) ──
    let r2024 = TestApp::ok(
        app.run(&owner, fx.company, "report.vendor_1099", json!({ "year": 2024 }))
            .await,
    );
    assert_eq!(r2024["grand_total"], 0);
    assert_eq!(r2024["total_bill_count"], 0);
}

#[tokio::test]
async fn vendor_1099_clock_permissions_rls_validation_and_mcp() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2025, 11, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;

    let fx_a = setup_company(&app, &owner).await;
    let fx_b = setup_company(&app, &owner).await;
    app.grant(fx_a.company, &viewer, Role::Viewer).await;

    let vendor_a = create_vendor(&app, &owner, fx_a.company, "Alpha Freelancer", Some("99-8877665"), true).await;
    let (bill_a, _) = post_bill_with_lines(
        &app,
        &owner,
        fx_a.company,
        vendor_a,
        "2025-10-01",
        "2025-10-31",
        json!([{ "account_id": fx_a.reportable_labor, "description": "Consulting", "quantity": "1", "unit_price_cents": 80_000 }]),
    )
    .await;
    record_and_apply_payment(
        &app,
        &owner,
        fx_a.company,
        vendor_a,
        "2025-10-20T12:00:00Z",
        80_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": bill_a, "amount_cents": 80_000 }]),
    )
    .await;

    // Viewer can read and gets default year from cx.now (2025); stranger gets not_found.
    let v_res = TestApp::ok(app.run(&viewer, fx_a.company, "report.vendor_1099", empty()).await);
    assert_eq!(v_res["year"], 2025);
    assert_eq!(v_res["grand_total"], 80_000);
    assert_eq!(v_res["vendors"][0]["tax_id"], "****7665");
    assert_eq!(
        code(app.run(&stranger, fx_a.company, "report.vendor_1099", empty()).await),
        "not_found"
    );

    // RLS isolation: Company B sees no vendors or totals.
    let b_res = TestApp::ok(app.run(&owner, fx_b.company, "report.vendor_1099", empty()).await);
    assert_eq!(b_res["grand_total"], 0);
    assert_eq!(b_res["vendors"].as_array().unwrap().len(), 0);
    assert_eq!(b_res["excluded_bills"].as_array().unwrap().len(), 0);

    // Input validation: out-of-range years and unknown fields refused.
    assert_eq!(
        code(
            app.run(&owner, fx_a.company, "report.vendor_1099", json!({ "year": 1899 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, fx_a.company, "report.vendor_1099", json!({ "year": 2101 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, fx_a.company, "report.vendor_1099", json!({ "extra": true }))
                .await
        ),
        "invalid_input"
    );

    // Agent permissions & MCP exposure.
    let (read_agent, read_key) = app.agent(fx_a.company, &owner, &[Permission::Read]).await;
    let (prep_agent, _) = app.agent(fx_a.company, &owner, &[Permission::Prepare]).await;
    assert_eq!(
        code(app.run(&prep_agent, fx_a.company, "report.vendor_1099", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, fx_b.company, "report.vendor_1099", empty()).await),
        "forbidden"
    );

    let tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "report_vendor_1099")
        .expect("report_vendor_1099 exposed over MCP");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_vendor_1099",
                "arguments": { "year": 2025 },
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["grand_total"], 80_000);
    assert_eq!(call["result"]["structuredContent"]["vendors"][0]["tax_id"], "****7665");
    assert!(!call.to_string().contains("99-8877665"));
}

/// Only confirmed vendor payments count toward Form 1099-NEC. A pending vendor
/// payment applied to a 1099-reportable bill is excluded until it is confirmed.
#[tokio::test]
async fn vendor_1099_excludes_pending_payments_until_confirmed() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;
    let vendor = create_vendor(
        &app,
        &owner,
        fx.company,
        "Pending Test Vendor",
        Some("12-3456789"),
        true,
    )
    .await;

    let (bill_id, _) = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        vendor,
        "2025-06-01",
        "2025-06-30",
        json!([{
            "account_id": fx.reportable_labor,
            "description": "Consulting",
            "quantity": "1",
            "unit_price_cents": 100_000,
        }]),
    )
    .await;

    // Pay $600 confirmed + $400 pending.
    record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        vendor,
        "2025-06-10T10:00:00Z",
        60_000,
        "ach",
        "confirmed",
        json!([{ "bill_id": bill_id, "amount_cents": 60_000 }]),
    )
    .await;
    let (pending_vp_id, _) = record_and_apply_payment(
        &app,
        &owner,
        fx.company,
        vendor,
        "2025-06-15T10:00:00Z",
        40_000,
        "check",
        "pending",
        json!([{ "bill_id": bill_id, "amount_cents": 40_000 }]),
    )
    .await;

    // Before confirmation: only the $600 confirmed payment counts.
    let before = TestApp::ok(
        app.run(&owner, fx.company, "report.vendor_1099", json!({ "year": 2025 }))
            .await,
    );
    assert_eq!(before["grand_total"], 60_000);
    assert_eq!(before["vendors"][0]["total_cents"], 60_000);
    assert_eq!(before["vendors"][0]["bill_count"], 1);

    // After confirming the pending payment: all $1,000 counts.
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "vendor_payment.confirm",
            json!({ "id": pending_vp_id }),
        )
        .await,
    );
    let after = TestApp::ok(
        app.run(&owner, fx.company, "report.vendor_1099", json!({ "year": 2025 }))
            .await,
    );
    assert_eq!(after["grand_total"], 100_000);
    assert_eq!(after["vendors"][0]["total_cents"], 100_000);
    assert_eq!(after["vendors"][0]["bill_count"], 1);
}

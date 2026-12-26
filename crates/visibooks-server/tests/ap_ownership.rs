//! Integration tests for per-vendor AP ownership (Issue #97):
//! - Ported from Rails `spec/requests/api/books/ap_ownership_spec.rb`,
//!   `spec/services/books/ap_ownership_spec.rb`, and
//!   `spec/services/books/payvy_bill_guards_spec.rb`.
//! - Covers `contact.set_ap_ownership` permissions (owner, direct admin,
//!   hosted workspace admin vs org member with explicit admin grant, editor,
//!   viewer, agent key), cross-company isolation, server-configured Payvy
//!   inbound domain validation, activation/rollback preconditions, atomic
//!   updates and `vendor_ap_owner_changed` events, all AP/contact guards
//!   through the single shared guard function, Payvy ledger recording context,
//!   and real PostgreSQL row-lock concurrency.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::organisation::OrgRole;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::organisations::OrganisationsClient;
use visibooks_store::access;

const TEST_INBOUND_DOMAIN: &str = "in.payvy.example";
const TEST_INBOUND_ADDR: &str = "northwind@in.payvy.example";

struct Fixture {
    app: TestApp,
    owner: Actor,
    company: Uuid,
    payvy_key: String,
    vendor_id: Uuid,
    other_vendor_id: Uuid,
    customer_id: Uuid,
    both_id: Uuid,
    bank_id: Uuid,
    expense_id: Uuid,
}

async fn setup() -> Option<Fixture> {
    let mut app = TestApp::new().await?;
    app.state.payvy_inbound_domain = Some(TEST_INBOUND_DOMAIN.to_owned());

    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let ap = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "2000",
                "name": "Accounts Payable",
                "account_type": "liability",
                "sub_type": "accounts_payable"
            }),
        )
        .await,
    );
    let ap_id = Uuid::parse_str(ap["account"]["id"].as_str().unwrap()).unwrap();

    let clearing = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1090",
                "name": "Undeposited Funds",
                "account_type": "asset",
                "sub_type": "clearing"
            }),
        )
        .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    let bank = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1010",
                "name": "Operating Checking",
                "account_type": "asset",
                "sub_type": "bank"
            }),
        )
        .await,
    );
    let bank_id = Uuid::parse_str(bank["account"]["id"].as_str().unwrap()).unwrap();

    let expense = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "5100",
                "name": "Hauling Expense",
                "account_type": "expense",
                "sub_type": "other_expense"
            }),
        )
        .await,
    );
    let expense_id = Uuid::parse_str(expense["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({
                "ap_account_id": ap_id,
                "payment_clearing_account_id": clearing_id
            }),
        )
        .await,
    );

    let vendor = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Metro Dumpster LLC",
                "contact_type": "vendor",
                "email": "billing@metrodumpster.example"
            }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();

    let other_vendor = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Harbor Logistics LLC",
                "contact_type": "vendor",
                "email": "ap@harborlogistics.example"
            }),
        )
        .await,
    );
    let other_vendor_id = Uuid::parse_str(other_vendor["contact"]["id"].as_str().unwrap()).unwrap();

    let customer = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Cedar Retail Corp",
                "contact_type": "customer",
                "email": "ar@cedarretail.example"
            }),
        )
        .await,
    );
    let customer_id = Uuid::parse_str(customer["contact"]["id"].as_str().unwrap()).unwrap();

    let both = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Summit Partners LLC",
                "contact_type": "both",
                "email": "ops@summitpartners.example"
            }),
        )
        .await,
    );
    let both_id = Uuid::parse_str(both["contact"]["id"].as_str().unwrap()).unwrap();

    let (_agent_actor, payvy_key) = app.agent(company, &owner, &[Permission::Read, Permission::Post]).await;

    Some(Fixture {
        app,
        owner,
        company,
        payvy_key,
        vendor_id,
        other_vendor_id,
        customer_id,
        both_id,
        bank_id,
        expense_id,
    })
}

impl Fixture {
    async fn switch_vendor(&self, vendor_id: Uuid, ap_owner: &str, inbound: Option<&str>) -> Value {
        self.app.set_now(self.app.now() + chrono::Duration::seconds(1));
        let mut input = json!({ "id": vendor_id, "ap_owner": ap_owner });
        if let Some(addr) = inbound {
            input["payvy_inbound_address"] = json!(addr);
        }
        TestApp::ok(
            self.app
                .confirm(&self.owner, self.company, "contact.set_ap_ownership", input)
                .await,
        )
    }

    async fn create_native_draft_bill(&self, contact_id: Uuid, inv_no: &str, amount: i64) -> Uuid {
        let created = TestApp::ok(
            self.app
                .run(
                    &self.owner,
                    self.company,
                    "bill.create",
                    json!({
                        "contact_id": contact_id,
                        "vendor_invoice_number": inv_no,
                        "issue_date": "2026-01-10",
                        "due_date": "2026-01-25",
                        "lines": [{
                            "account_id": self.expense_id,
                            "description": "Container service",
                            "unit_price_cents": amount
                        }]
                    }),
                )
                .await,
        );
        Uuid::parse_str(created["bill"]["id"].as_str().unwrap()).unwrap()
    }

    async fn create_native_posted_bill(&self, contact_id: Uuid, inv_no: &str, amount: i64) -> Uuid {
        let id = self.create_native_draft_bill(contact_id, inv_no, amount).await;
        TestApp::ok(
            self.app
                .confirm(&self.owner, self.company, "bill.post", json!({ "id": id }))
                .await,
        );
        id
    }

    async fn payvy_request(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let router = visibooks_server::router(self.app.state.clone());
        let builder = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.payvy_key))
            .header("content-type", "application/json");
        let req_body = match body {
            Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
            None => Body::empty(),
        };
        let req = builder.body(req_body).unwrap();
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, parsed)
    }

    async fn post_payvy_bill(&self, ext_id: &str, contact_id: Uuid, inv_no: &str, amount: i64) -> Uuid {
        let (status, body) = self
            .payvy_request(
                Method::PUT,
                &format!("/api/v1/books/bills/by_external/payvy/{ext_id}"),
                Some(json!({
                    "bill": {
                        "contact_id": contact_id,
                        "vendor_invoice_number": inv_no,
                        "issue_date": "2026-01-12",
                        "due_date": "2026-01-27",
                        "currency": "USD",
                        "lines": [{
                            "account_id": self.expense_id,
                            "description": "Payvy recorded service",
                            "amount_cents": amount
                        }]
                    }
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "payvy put_bill failed: {body}");
        Uuid::parse_str(body["data"]["id"].as_str().unwrap()).unwrap()
    }

    async fn post_payvy_payment(&self, ext_id: &str, contact_id: Uuid, bill_id: Uuid, amount: i64) -> Uuid {
        let (status, body) = self
            .payvy_request(
                Method::PUT,
                &format!("/api/v1/books/vendor_payments/by_external/payvy/{ext_id}"),
                Some(json!({
                    "payment": {
                        "contact_id": contact_id,
                        "bank_account_id": self.bank_id,
                        "paid_on": "2026-01-14",
                        "amount_cents": amount,
                        "currency": "USD",
                        "method": "ach",
                        "applications": [{ "bill_id": bill_id, "amount_cents": amount }]
                    }
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "payvy put_vendor_payment failed: {body}");
        Uuid::parse_str(body["data"]["id"].as_str().unwrap()).unwrap()
    }
}

#[tokio::test]
async fn defaults_to_visibooks_audits_switch_and_rollback_and_blocks_ordinary_contact_updates() {
    let Some(fx) = setup().await else { return };

    // Contact reads default to ap_owner="visibooks"; settings exposes payvy_inbound_address=null.
    let c_get = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.get", json!({ "id": fx.vendor_id }))
            .await,
    );
    assert_eq!(c_get["contact"]["ap_owner"], "visibooks");

    let c_list = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.list", json!({ "type": "vendor" }))
            .await,
    );
    assert!(
        c_list["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ap_owner"] == "visibooks")
    );

    let v_get = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor.get",
                json!({ "contact_id": fx.vendor_id }),
            )
            .await,
    );
    assert_eq!(v_get["vendor"]["ap_owner"], "visibooks");

    let s_get = TestApp::ok(fx.app.run(&fx.owner, fx.company, "settings.get", empty()).await);
    assert!(s_get["settings"]["payvy_inbound_address"].is_null());

    // Create a native posted bill before switching to prove switch/rollback never move or void bills.
    let existing_bill_id = fx.create_native_posted_bill(fx.vendor_id, "NV-100", 12_500).await;

    // Requires confirmation token (high-stakes confirmed command).
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({
                        "id": fx.vendor_id,
                        "ap_owner": "payvy",
                        "payvy_inbound_address": TEST_INBOUND_ADDR
                    })
                )
                .await
        ),
        "needs_confirmation"
    );

    // Preview rolls back without mutating contact or settings.
    let preview = TestApp::ok(
        fx.app
            .preview(
                &fx.owner,
                fx.company,
                "contact.set_ap_ownership",
                json!({
                    "id": fx.vendor_id,
                    "ap_owner": "payvy",
                    "payvy_inbound_address": TEST_INBOUND_ADDR
                }),
            )
            .await,
    );
    assert_eq!(preview["contact"]["ap_owner"], "payvy");
    assert_eq!(preview["payvy_inbound_address"], TEST_INBOUND_ADDR);
    assert!(preview["confirm_token"].as_str().is_some());

    let after_preview = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.get", json!({ "id": fx.vendor_id }))
            .await,
    );
    assert_eq!(after_preview["contact"]["ap_owner"], "visibooks");

    // Commit switch atomically.
    let switched = fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;
    assert_eq!(switched["contact"]["ap_owner"], "payvy");
    assert_eq!(switched["payvy_inbound_address"], TEST_INBOUND_ADDR);

    // Payvy catalog API exposes ap_owner (#97 seam resolved).
    let (status, payvy_contacts) = fx
        .payvy_request(Method::GET, "/api/v1/books/contacts?contact_type=vendor", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let metro = payvy_contacts["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == fx.vendor_id.to_string())
        .expect("vendor present in payvy catalog");
    assert_eq!(metro["ap_owner"], "payvy");

    // Settings read exposes effective payvy_inbound_address; settings.update refuses it and preserves it.
    let s_after = TestApp::ok(fx.app.run(&fx.owner, fx.company, "settings.get", empty()).await);
    assert_eq!(s_after["settings"]["payvy_inbound_address"], TEST_INBOUND_ADDR);
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "settings.update",
                    json!({ "payvy_inbound_address": "other@in.payvy.example" })
                )
                .await
        ),
        "invalid_input"
    );
    let s_upd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "settings.update", json!({ "ai_enabled": true }))
            .await,
    );
    assert_eq!(s_upd["settings"]["payvy_inbound_address"], TEST_INBOUND_ADDR);

    // Ordinary contact create & update never accept ap_owner.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.create",
                    json!({
                        "name": "Sneaky Vendor",
                        "contact_type": "vendor",
                        "ap_owner": "payvy"
                    })
                )
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.update",
                    json!({
                        "id": fx.vendor_id,
                        "name": "Metro Dumpster Renamed",
                        "ap_owner": "visibooks"
                    })
                )
                .await
        ),
        "invalid_input"
    );

    // Legitimate rename succeeds while preserving ap_owner="payvy".
    let renamed = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.update",
                json!({ "id": fx.vendor_id, "name": "Metro Dumpster Renamed" }),
            )
            .await,
    );
    assert_eq!(renamed["contact"]["name"], "Metro Dumpster Renamed");
    assert_eq!(renamed["contact"]["ap_owner"], "payvy");

    // Changing contact_type to customer while Payvy-owned is refused.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.update",
                    json!({ "id": fx.vendor_id, "contact_type": "customer" })
                )
                .await
        ),
        "ap_owner_payvy"
    );

    // Re-applying identical state fails with no_change.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({
                        "id": fx.vendor_id,
                        "ap_owner": "payvy",
                        "payvy_inbound_address": TEST_INBOUND_ADDR
                    })
                )
                .await
        ),
        "no_change"
    );

    // Audit event recorded with actor, previous, ap_owner, and destination.
    let events = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "event.list",
                json!({ "kind": "vendor_ap_owner_changed" }),
            )
            .await,
    );
    let ev_list = events["events"].as_array().unwrap();
    assert_eq!(ev_list.len(), 1);
    let Actor::Person { person_id: owner_id } = fx.owner else {
        unreachable!()
    };
    assert_eq!(ev_list[0]["payload"]["contact_id"], fx.vendor_id.to_string());
    assert_eq!(ev_list[0]["payload"]["actor_id"], owner_id.to_string());
    assert_eq!(ev_list[0]["payload"]["previous"], "visibooks");
    assert_eq!(ev_list[0]["payload"]["ap_owner"], "payvy");
    assert_eq!(ev_list[0]["payload"]["payvy_inbound_address"], TEST_INBOUND_ADDR);

    // Existing native bill was untouched by switch.
    let bill_after_switch = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": existing_bill_id }))
            .await,
    );
    assert_eq!(bill_after_switch["bill"]["status"], "posted");
    assert_eq!(bill_after_switch["bill"]["contact_id"], fx.vendor_id.to_string());

    // Rollback to visibooks succeeds with existing native open bill untouched.
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");
    let bill_after_rollback = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": existing_bill_id }))
            .await,
    );
    assert_eq!(bill_after_rollback["bill"]["status"], "posted");
    assert_eq!(bill_after_rollback["bill"]["balance_due_cents"], 12_500);
}

#[tokio::test]
async fn enforces_permissions_vendor_type_and_cross_company_isolation() {
    let Some(fx) = setup().await else { return };

    let viewer = fx.app.person("Val Viewer").await;
    let accountant = fx.app.person("Alex Editor").await;
    let admin = fx.app.person("Ada Admin").await;
    let stranger = fx.app.person("Sam Stranger").await;

    fx.app.grant(fx.company, &viewer, Role::Viewer).await;
    fx.app.grant(fx.company, &accountant, Role::Accountant).await;
    fx.app.grant(fx.company, &admin, Role::Admin).await;

    let (agent, _raw) = fx
        .app
        .agent(
            fx.company,
            &fx.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let input = json!({
        "id": fx.vendor_id,
        "ap_owner": "payvy",
        "payvy_inbound_address": TEST_INBOUND_ADDR
    });

    // Viewer, accountant (editor), and API/agent keys are refused.
    assert_eq!(
        code(
            fx.app
                .preview(&viewer, fx.company, "contact.set_ap_ownership", input.clone())
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            fx.app
                .preview(&accountant, fx.company, "contact.set_ap_ownership", input.clone())
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            fx.app
                .preview(&agent, fx.company, "contact.set_ap_ownership", input.clone())
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            fx.app
                .preview(&stranger, fx.company, "contact.set_ap_ownership", input.clone())
                .await
        ),
        "not_found"
    );

    // Direct admin succeeds.
    let ok = TestApp::ok(
        fx.app
            .confirm(&admin, fx.company, "contact.set_ap_ownership", input)
            .await,
    );
    assert_eq!(ok["contact"]["ap_owner"], "payvy");

    // Customer-only contact refused; dual-sided (`both`) contact allowed.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({ "id": fx.customer_id, "ap_owner": "payvy" })
                )
                .await
        ),
        "ap_ownership_requires_vendor"
    );
    let both_ok = fx.switch_vendor(fx.both_id, "payvy", None).await;
    assert_eq!(both_ok["contact"]["ap_owner"], "payvy");

    // Another company's contact is never exposed (returns not_found).
    let other_company = fx.app.company(&stranger).await;
    let other_contact = TestApp::ok(
        fx.app
            .run(
                &stranger,
                other_company,
                "contact.create",
                json!({ "name": "Other Co Vendor", "contact_type": "vendor" }),
            )
            .await,
    );
    let other_id = Uuid::parse_str(other_contact["contact"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({ "id": other_id, "ap_owner": "payvy" })
                )
                .await
        ),
        "not_found"
    );
}

#[derive(Clone)]
struct MiniOrgsState {
    org_id: Uuid,
    roles_by_sub: Arc<Mutex<HashMap<String, OrgRole>>>,
}

#[derive(Deserialize)]
struct MiniOrgsQuery {
    sub: Option<String>,
    organisation_id: Option<Uuid>,
}

async fn mini_orgs_handler(State(st): State<MiniOrgsState>, Query(q): Query<MiniOrgsQuery>) -> Response {
    let Some(sub) = q.sub else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    };
    let roles = st.roles_by_sub.lock().unwrap();
    let Some(&role) = roles.get(&sub) else {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
    };
    let target = q.organisation_id.unwrap_or(st.org_id);
    if target != st.org_id {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
    }
    axum::Json(json!({
        "entitlement": { "plan": "bundle", "until": null, "grace": false, "max_age": 300, "stale_ok": 86400 },
        "organisations": [{
            "organisation_id": st.org_id,
            "name": "Northwind Workspace",
            "role": role.as_str(),
            "app_enabled": true
        }]
    }))
    .into_response()
}

#[tokio::test]
async fn hosted_mode_requires_direct_workspace_admin_and_refuses_org_member_with_explicit_admin_grant() {
    let Some(mut app) = TestApp::new().await else { return };
    app.state.payvy_inbound_domain = Some(TEST_INBOUND_DOMAIN.to_owned());

    let org_id = Uuid::new_v4();
    let roles_by_sub = Arc::new(Mutex::new(HashMap::new()));
    let st = MiniOrgsState {
        org_id,
        roles_by_sub: roles_by_sub.clone(),
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Router::new()
        .route("/api/apps/organisations", get(mini_orgs_handler))
        .with_state(st);
    tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });

    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(format!("http://{addr}"), "cid", "csec").unwrap(),
    ));

    let org_admin = app.person("Direct Workspace Admin").await;
    let org_member_with_books_admin = app.person("Delegated Books Admin").await;

    let mut tx = app.store.begin_unscoped().await.unwrap();
    let company = access::create_company_in_organisation(&mut tx, "Hosted Co", "USD", 1, org_id, app.now())
        .await
        .unwrap();
    let Actor::Person { person_id: admin_pid } = org_admin else {
        unreachable!()
    };
    let Actor::Person { person_id: member_pid } = org_member_with_books_admin else {
        unreachable!()
    };
    let admin_sub = access::get_person(&mut tx, admin_pid).await.unwrap().unwrap().subject;
    let member_sub = access::get_person(&mut tx, member_pid).await.unwrap().unwrap().subject;
    access::set_grant(&mut tx, company.id, member_pid, Role::Admin, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    roles_by_sub.lock().unwrap().insert(admin_sub, OrgRole::Admin);
    roles_by_sub.lock().unwrap().insert(member_sub, OrgRole::Member);

    let vendor = TestApp::ok(
        app.run(
            &org_admin,
            company.id,
            "contact.create",
            json!({ "name": "Metro Dumpster", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();

    // Org member with an explicit Books Admin grant is NOT a direct workspace
    // admin -> refused with ap_ownership_admin_required!
    assert_eq!(
        code(
            app.preview(
                &org_member_with_books_admin,
                company.id,
                "contact.set_ap_ownership",
                json!({
                    "id": vendor_id,
                    "ap_owner": "payvy",
                    "payvy_inbound_address": TEST_INBOUND_ADDR
                })
            )
            .await
        ),
        "ap_ownership_admin_required"
    );

    // Direct workspace admin succeeds!
    let ok = TestApp::ok(
        app.confirm(
            &org_admin,
            company.id,
            "contact.set_ap_ownership",
            json!({
                "id": vendor_id,
                "ap_owner": "payvy",
                "payvy_inbound_address": TEST_INBOUND_ADDR
            }),
        )
        .await,
    );
    assert_eq!(ok["contact"]["ap_owner"], "payvy");
}

#[tokio::test]
async fn refuses_unset_domain_and_invalid_or_missing_inbound_address_atomically() {
    let Some(mut fx) = setup().await else { return };

    // When server's payvy_inbound_domain is unset, refuse even when an address is passed.
    fx.app.state.payvy_inbound_domain = None;
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({
                        "id": fx.vendor_id,
                        "ap_owner": "payvy",
                        "payvy_inbound_address": TEST_INBOUND_ADDR
                    })
                )
                .await
        ),
        "payvy_inbound_domain_not_configured"
    );

    // Configure domain on server.
    fx.app.state.payvy_inbound_domain = Some(TEST_INBOUND_DOMAIN.to_owned());

    // Activating without any inbound address configured refuses.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({ "id": fx.vendor_id, "ap_owner": "payvy" })
                )
                .await
        ),
        "payvy_inbound_address_required"
    );

    // Invalid addresses refuse atomically without changing contact or settings.
    for bad in [
        "bad@evil.example",
        "bad@sub.in.payvy.example",
        "a@in.payvy.example, b@in.payvy.example",
        "Company <a@in.payvy.example>",
        "",
    ] {
        assert_eq!(
            code(
                fx.app
                    .preview(
                        &fx.owner,
                        fx.company,
                        "contact.set_ap_ownership",
                        json!({
                            "id": fx.vendor_id,
                            "ap_owner": "payvy",
                            "payvy_inbound_address": bad
                        })
                    )
                    .await
            ),
            "invalid_payvy_inbound_address",
            "expected {bad:?} to be refused"
        );
    }

    let c_get = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.get", json!({ "id": fx.vendor_id }))
            .await,
    );
    assert_eq!(c_get["contact"]["ap_owner"], "visibooks");
    let s_get = TestApp::ok(fx.app.run(&fx.owner, fx.company, "settings.get", empty()).await);
    assert!(s_get["settings"]["payvy_inbound_address"].is_null());

    // Valid activation succeeds, and rollback to visibooks still works even if
    // the server's payvy_inbound_domain is later unset.
    fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;
    fx.app.state.payvy_inbound_domain = None;
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");
}

#[tokio::test]
async fn blocks_activation_while_pending_vendor_payments_exist() {
    let Some(fx) = setup().await else { return };

    let pending_vp = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_payment.record",
                json!({
                    "contact_id": fx.vendor_id,
                    "paid_at": "2026-01-13",
                    "amount_cents": 5000,
                    "method": "ach",
                    "status": "pending"
                }),
            )
            .await,
    );
    let vp_id = Uuid::parse_str(pending_vp["vendor_payment"]["id"].as_str().unwrap()).unwrap();

    // Activation refused atomically: neither ap_owner nor payvy_inbound_address changes.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({
                        "id": fx.vendor_id,
                        "ap_owner": "payvy",
                        "payvy_inbound_address": TEST_INBOUND_ADDR
                    })
                )
                .await
        ),
        "pending_vendor_payments"
    );
    let s = TestApp::ok(fx.app.run(&fx.owner, fx.company, "settings.get", empty()).await);
    assert!(s["settings"]["payvy_inbound_address"].is_null());

    // Once confirmed, switching succeeds.
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.confirm", json!({ "id": vp_id }))
            .await,
    );
    let switched = fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;
    assert_eq!(switched["contact"]["ap_owner"], "payvy");
}

#[tokio::test]
async fn blocks_rollback_while_open_payvy_bills_or_uncleared_payvy_payments_exist() {
    let Some(fx) = setup().await else { return };

    // Native open bill does NOT block rollback.
    let _native_open = fx.create_native_posted_bill(fx.vendor_id, "NAT-1", 8_000).await;
    fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");

    // 1. Open Payvy bill blocks rollback; voiding it unblocks rollback.
    fx.switch_vendor(fx.vendor_id, "payvy", None).await;
    let pv_bill_1 = fx
        .post_payvy_bill("pv-roll-bill-1", fx.vendor_id, "PV-101", 15_000)
        .await;
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({ "id": fx.vendor_id, "ap_owner": "visibooks" })
                )
                .await
        ),
        "open_payvy_bills"
    );
    let (void_status, _) = fx
        .payvy_request(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/pv-roll-bill-1/void",
            None,
        )
        .await;
    assert_eq!(void_status, StatusCode::OK);
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");
    let _ = pv_bill_1;

    // 2. Paid Payvy bill + uncleared Payvy payment blocks rollback; clearing
    //    settlement via bank outflow unblocks rollback.
    fx.switch_vendor(fx.vendor_id, "payvy", None).await;
    let pv_bill_2 = fx
        .post_payvy_bill("pv-roll-bill-2", fx.vendor_id, "PV-102", 20_000)
        .await;
    let pv_pay_2 = fx
        .post_payvy_payment("pv-roll-pay-2", fx.vendor_id, pv_bill_2, 20_000)
        .await;

    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.set_ap_ownership",
                    json!({ "id": fx.vendor_id, "ap_owner": "visibooks" })
                )
                .await
        ),
        "uncleared_payvy_payments"
    );

    // Create a bank feed outflow and settle the Payvy payment against it.
    let conn = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "connection.create",
                json!({
                    "provider": "csv",
                    "name": "Checking Feed",
                    "account_ids": [fx.bank_id]
                }),
            )
            .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_account_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let mut tx = fx.app.store.begin(fx.company).await.unwrap();
    let inserted = visibooks_store::bank_transactions::insert_imported(
        &mut tx,
        fx.company,
        &visibooks_store::bank_transactions::NewImportedTransaction {
            connection_id,
            feed_account_id,
            external_id: "bank-out-1",
            posted_on: chrono::NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
            amount: visibooks_domain::Cents(-20_000),
            description: Some("ACH Metro Dumpster"),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: Some(fx.vendor_id),
            batch_ref: None,
        },
        fx.app.now(),
    )
    .await
    .unwrap()
    .into_transaction();
    tx.commit().await.unwrap();

    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "clearing.settle",
                json!({
                    "imported_transaction_id": inserted.id,
                    "payment_ids": [pv_pay_2]
                }),
            )
            .await,
    );

    // Now the Payvy payment is cleared -> rollback succeeds!
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");

    // 3. Voided Payvy payment does NOT block rollback.
    fx.switch_vendor(fx.vendor_id, "payvy", None).await;
    let pv_bill_3 = fx
        .post_payvy_bill("pv-roll-bill-3", fx.vendor_id, "PV-103", 9_000)
        .await;
    let _pv_pay_3 = fx
        .post_payvy_payment("pv-roll-pay-3", fx.vendor_id, pv_bill_3, 9_000)
        .await;
    let (v_pay_status, _) = fx
        .payvy_request(
            Method::POST,
            "/api/v1/books/vendor_payments/by_external/payvy/pv-roll-pay-3/void",
            None,
        )
        .await;
    assert_eq!(v_pay_status, StatusCode::OK);
    let (v_bill_status, _) = fx
        .payvy_request(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/pv-roll-bill-3/void",
            None,
        )
        .await;
    assert_eq!(v_bill_status, StatusCode::OK);
    let rolled = fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    assert_eq!(rolled["contact"]["ap_owner"], "visibooks");
}

#[tokio::test]
async fn guards_bill_create_move_post_and_bulk_post_and_allows_payvy_recording() {
    let Some(fx) = setup().await else { return };

    // Draft created before the switch, plus a VisiBooks vendor's draft.
    let draft_before = fx.create_native_draft_bill(fx.vendor_id, "PRE-DRAFT-1", 4_500).await;
    let other_draft = fx
        .create_native_draft_bill(fx.other_vendor_id, "OTHER-DRAFT-1", 6_000)
        .await;

    fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;

    // 1. bill.create refused for Payvy-owned vendor — even when spoofing external_source="payvy".
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "bill.create",
                    json!({
                        "contact_id": fx.vendor_id,
                        "vendor_invoice_number": "SPOOF-1",
                        "issue_date": "2026-01-14",
                        "due_date": "2026-01-29",
                        "external_source": "payvy",
                        "external_id": "fake-ext-1",
                        "lines": [{ "account_id": fx.expense_id, "unit_price_cents": 1000 }]
                    })
                )
                .await
        ),
        "ap_owner_payvy"
    );

    // 2. Draft bill cannot escape the gate by changing its vendor away from Payvy-owned vendor.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "bill.update",
                    json!({ "id": draft_before, "contact_id": fx.other_vendor_id })
                )
                .await
        ),
        "ap_owner_payvy"
    );
    let still_original = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": draft_before }))
            .await,
    );
    assert_eq!(still_original["bill"]["contact_id"], fx.vendor_id.to_string());

    // 3. Another vendor's draft cannot be moved ONTO a Payvy-owned vendor.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "bill.update",
                    json!({ "id": other_draft, "contact_id": fx.vendor_id })
                )
                .await
        ),
        "ap_owner_payvy"
    );

    // 4. Posting a draft bill for a Payvy-owned vendor is refused.
    assert_eq!(
        code(
            fx.app
                .preview(&fx.owner, fx.company, "bill.post", json!({ "id": draft_before }))
                .await
        ),
        "ap_owner_payvy"
    );

    // 5. Bulk post refuses the Payvy vendor's bill while posting the VisiBooks vendor's bill.
    let bulk = TestApp::ok(
        fx.app
            .confirm(
                &fx.owner,
                fx.company,
                "bill.bulk_post",
                json!({ "bill_ids": [draft_before, other_draft] }),
            )
            .await,
    );
    assert_eq!(bulk["posted"], 1);
    assert_eq!(bulk["failed"], 1);
    assert_eq!(bulk["posted_bill_ids"][0], other_draft.to_string());
    assert_eq!(bulk["failures"][0]["bill_id"], draft_before.to_string());
    assert_eq!(bulk["failures"][0]["code"], "ap_owner_payvy");

    // 6. Payvy ledger API (`payvy.post_bill`) succeeds for the Payvy-owned vendor,
    //    and voiding remains allowed.
    let pv_bill_id = fx.post_payvy_bill("pv-owned-1", fx.vendor_id, "PV-201", 7_500).await;
    let voided = TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "bill.void", json!({ "id": pv_bill_id }))
            .await,
    );
    assert_eq!(voided["bill"]["status"], "void");
}

#[tokio::test]
async fn guards_payvy_posted_bill_settlement_even_while_vendor_is_visibooks() {
    let Some(fx) = setup().await else { return };

    // Vendor stays ap_owner="visibooks" (cutover order).
    let payvy_bill_id = fx.post_payvy_bill("pv-cutover-1", fx.vendor_id, "PV-301", 10_000).await;
    let native_bill_id = fx.create_native_posted_bill(fx.vendor_id, "NAT-301", 10_000).await;

    // Record an existing confirmed vendor payment (credit on account) + a posted debit note.
    let vp_res = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_payment.record",
                json!({
                    "contact_id": fx.vendor_id,
                    "paid_at": "2026-01-14",
                    "amount_cents": 3_000,
                    "method": "ach",
                    "status": "confirmed"
                }),
            )
            .await,
    );
    let vp_id = Uuid::parse_str(vp_res["vendor_payment"]["id"].as_str().unwrap()).unwrap();

    let dn_draft = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "debit_note.create",
                json!({
                    "contact_id": fx.vendor_id,
                    "issue_date": "2026-01-14",
                    "lines": [{
                        "account_id": fx.expense_id,
                        "description": "Damaged unit credit",
                        "unit_price_cents": 2_000
                    }]
                }),
            )
            .await,
    );
    let dn_id = Uuid::parse_str(dn_draft["debit_note"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "debit_note.post", json!({ "id": dn_id }))
            .await,
    );

    // 1. Existing vendor payment apply -> refused with payvy_posted_bill.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "vendor_payment.apply",
                    json!({
                        "vendor_payment_id": vp_id,
                        "applications": [{ "bill_id": payvy_bill_id, "amount_cents": 1_000 }]
                    })
                )
                .await
        ),
        "payvy_posted_bill"
    );

    // 2. Record-and-apply (Shape 3 / apply_vendor_payment) -> refused, creating ZERO payments.
    let vp_count_before = TestApp::ok(fx.app.run(&fx.owner, fx.company, "vendor_payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap();
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "vendor_payment.apply",
                    json!({
                        "contact_id": fx.vendor_id,
                        "paid_at": "2026-01-14",
                        "amount_cents": 1_000,
                        "method": "ach",
                        "applications": [{ "bill_id": payvy_bill_id, "amount_cents": 1_000 }]
                    })
                )
                .await
        ),
        "payvy_posted_bill"
    );
    let vp_count_after = TestApp::ok(fx.app.run(&fx.owner, fx.company, "vendor_payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap();
    assert_eq!(vp_count_after, vp_count_before);

    // 2b. MCP `apply_vendor_payment` (via /mcp JSON-RPC) -> refused with payvy_posted_bill.
    let (_mcp_agent, mcp_key) = fx
        .app
        .agent(
            fx.company,
            &fx.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let mcp_req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("authorization", format!("Bearer {mcp_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "apply_vendor_payment",
                    "arguments": {
                        "dry_run": true,
                        "applications": [{ "bill_id": payvy_bill_id, "amount_cents": 1_000 }]
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let mcp_resp = visibooks_server::router(fx.app.state.clone())
        .oneshot(mcp_req)
        .await
        .unwrap();
    let mcp_json: Value = serde_json::from_slice(&mcp_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(mcp_json["result"]["isError"], true, "expected MCP error: {mcp_json}");
    let mcp_err_text = mcp_json["result"]["content"][0]["text"].as_str().unwrap();
    let mcp_err_val: Value = serde_json::from_str(mcp_err_text).unwrap();
    assert_eq!(mcp_err_val["code"], "payvy_posted_bill");

    // 3. Duplicate payment apply (Shape 2) -> refused.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "vendor_payment.apply",
                    json!({
                        "duplicate_of_vendor_payment_id": vp_id,
                        "amount_cents": 1_000,
                        "applications": [{ "bill_id": payvy_bill_id, "amount_cents": 1_000 }]
                    })
                )
                .await
        ),
        "payvy_posted_bill"
    );

    // 4. Debit note apply -> refused.
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "debit_note.apply",
                    json!({
                        "id": dn_id,
                        "applications": [{ "bill_id": payvy_bill_id, "amount_cents": 1_000 }]
                    })
                )
                .await
        ),
        "payvy_posted_bill"
    );

    // 5. Vendor credit draw-down -> refused (with credit on account).
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "vendor_credit.draw_down",
                    json!({ "bill_id": payvy_bill_id })
                )
                .await
        ),
        "payvy_posted_bill"
    );

    // 6. Native bill for the SAME vendor remains settleable by all VisiBooks paths!
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "debit_note.apply",
                json!({
                    "id": dn_id,
                    "applications": [{ "bill_id": native_bill_id, "amount_cents": 2_000 }]
                }),
            )
            .await,
    );
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_credit.draw_down",
                json!({ "bill_id": native_bill_id, "limit_cents": 3_000 }),
            )
            .await,
    );
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_payment.apply",
                json!({
                    "contact_id": fx.vendor_id,
                    "paid_at": "2026-01-14",
                    "amount_cents": 5_000,
                    "method": "ach",
                    "applications": [{ "bill_id": native_bill_id, "amount_cents": 5_000 }]
                }),
            )
            .await,
    );
    let native_after = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": native_bill_id }))
            .await,
    );
    assert_eq!(native_after["bill"]["balance_due_cents"], 0);

    // Even when zero vendor credit remains, vendor_credit.draw_down on payvy_bill
    // still refuses with payvy_posted_bill (not no_change).
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "vendor_credit.draw_down",
                    json!({ "bill_id": payvy_bill_id })
                )
                .await
        ),
        "payvy_posted_bill"
    );

    // 7. Payvy ledger API (`payvy.post_vendor_payment`) SUCCEEDS in paying the Payvy bill!
    let pv_pay_id = fx
        .post_payvy_payment("pv-cutover-pay-1", fx.vendor_id, payvy_bill_id, 10_000)
        .await;
    let payvy_after = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": payvy_bill_id }))
            .await,
    );
    assert_eq!(payvy_after["bill"]["balance_due_cents"], 0);

    // 8. Reversing/voiding stays allowed on the Payvy payment and Payvy bill.
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "vendor_payment.void", json!({ "id": pv_pay_id }))
            .await,
    );
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "bill.void", json!({ "id": payvy_bill_id }))
            .await,
    );
}

#[tokio::test]
async fn guards_contact_merge_and_delete_for_payvy_owned_vendors() {
    let Some(fx) = setup().await else { return };

    fx.switch_vendor(fx.vendor_id, "payvy", Some(TEST_INBOUND_ADDR)).await;

    // Cannot merge a Payvy-owned vendor away (as merged_contact_id).
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.merge",
                    json!({
                        "survivor_contact_id": fx.other_vendor_id,
                        "merged_contact_id": fx.vendor_id
                    })
                )
                .await
        ),
        "ap_owner_payvy"
    );

    // Cannot merge into a Payvy-owned vendor either (as survivor_contact_id).
    assert_eq!(
        code(
            fx.app
                .preview(
                    &fx.owner,
                    fx.company,
                    "contact.merge",
                    json!({
                        "survivor_contact_id": fx.vendor_id,
                        "merged_contact_id": fx.other_vendor_id
                    })
                )
                .await
        ),
        "ap_owner_payvy"
    );

    // Cannot delete a Payvy-owned vendor.
    assert_eq!(
        code(
            fx.app
                .preview(&fx.owner, fx.company, "contact.delete", json!({ "id": fx.vendor_id }))
                .await
        ),
        "ap_owner_payvy"
    );

    // Vendor still intact and Payvy-owned.
    let c = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.get", json!({ "id": fx.vendor_id }))
            .await,
    );
    assert_eq!(c["contact"]["ap_owner"], "payvy");

    // Switching back to visibooks allows merge/delete again.
    fx.switch_vendor(fx.vendor_id, "visibooks", None).await;
    let deleted = TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "contact.delete", json!({ "id": fx.vendor_id }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);
}

#[tokio::test]
async fn postgres_concurrency_serializes_ownership_switch_with_bill_post_on_contact_row_lock() {
    let Some(fx) = setup().await else { return };

    let draft_id = fx.create_native_draft_bill(fx.vendor_id, "RACE-1", 5_000).await;

    // Preview while vendor is still visibooks to obtain a valid confirm_token
    // BEFORE the switch happens.
    let preview = TestApp::ok(
        fx.app
            .preview(&fx.owner, fx.company, "bill.post", json!({ "id": draft_id }))
            .await,
    );
    let token = preview["confirm_token"].as_str().unwrap().to_owned();

    // Connection 1 locks the vendor row `FOR UPDATE` and flips `ap_owner = 'payvy'`
    // inside an uncommitted transaction.
    let mut tx1 = fx.app.store.begin(fx.company).await.unwrap();
    let locked_owner: String = sqlx::query("SELECT ap_owner FROM contacts WHERE id = $1 FOR UPDATE")
        .bind(fx.vendor_id)
        .fetch_one(&mut *tx1)
        .await
        .unwrap()
        .get("ap_owner");
    assert_eq!(locked_owner, "visibooks");
    sqlx::query("UPDATE contacts SET ap_owner = 'payvy' WHERE id = $1")
        .bind(fx.vendor_id)
        .execute(&mut *tx1)
        .await
        .unwrap();

    // Launch `bill.post` concurrently on connection 2: it MUST block waiting
    // on the contact row lock (never reading the stale pre-switch value).
    let state2 = fx.app.state.clone();
    let owner2 = fx.owner.clone();
    let company2 = fx.company;
    let post_task = tokio::spawn(async move {
        visibooks_server::commands::run(
            &state2,
            &owner2,
            company2,
            "bill.post",
            json!({ "id": draft_id }),
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(token),
            },
        )
        .await
    });

    // Give task 2 a moment to reach the contact row lock and verify it is blocked.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert!(
        !post_task.is_finished(),
        "bill.post must wait on the locked contact row instead of reading a stale snapshot"
    );

    // Commit tx1: `bill.post` wakes up, reads fresh `ap_owner = 'payvy'`, and refuses!
    tx1.commit().await.unwrap();
    let post_res = post_task.await.unwrap();
    assert_eq!(code(post_res), "ap_owner_payvy");

    // Bill remains draft.
    let bill = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": draft_id }))
            .await,
    );
    assert_eq!(bill["bill"]["status"], "draft");
}

#[tokio::test]
async fn external_upsert_and_public_v1_contacts_expose_ap_owner_and_never_accept_it() {
    let Some(fx) = setup().await else { return };

    // `contact.upsert_by_external` rejects `ap_owner` on create.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.upsert_by_external",
                    json!({
                        "external_source": "fieldops",
                        "external_id": "v-ext-1",
                        "name": "Bridgeway Supply LLC",
                        "contact_type": "vendor",
                        "ap_owner": "payvy"
                    })
                )
                .await
        ),
        "invalid_input"
    );

    // Valid upsert creates with default `ap_owner = "visibooks"`.
    let created = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.upsert_by_external",
                json!({
                    "external_source": "fieldops",
                    "external_id": "v-ext-1",
                    "name": "Bridgeway Supply LLC",
                    "contact_type": "vendor"
                }),
            )
            .await,
    );
    assert_eq!(created["created"], true);
    assert_eq!(created["contact"]["ap_owner"], "visibooks");
    let ext_contact_id = Uuid::parse_str(created["contact"]["id"].as_str().unwrap()).unwrap();

    // `contact.get_by_external_id` exposes `ap_owner`.
    let fetched = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.get_by_external_id",
                json!({ "external_id": "v-ext-1" }),
            )
            .await,
    );
    assert_eq!(fetched["contact"]["ap_owner"], "visibooks");

    // Switch this vendor to Payvy.
    fx.switch_vendor(ext_contact_id, "payvy", Some(TEST_INBOUND_ADDR)).await;

    // `contact.upsert_by_external` still refuses `ap_owner` on update, and a
    // legitimate upsert preserves `ap_owner = "payvy"`.
    assert_eq!(
        code(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "contact.upsert_by_external",
                    json!({
                        "external_source": "fieldops",
                        "external_id": "v-ext-1",
                        "name": "Bridgeway Supply Inc",
                        "ap_owner": "visibooks"
                    })
                )
                .await
        ),
        "invalid_input"
    );
    let updated = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.upsert_by_external",
                json!({
                    "external_source": "fieldops",
                    "external_id": "v-ext-1",
                    "name": "Bridgeway Supply Inc"
                }),
            )
            .await,
    );
    assert_eq!(updated["created"], false);
    assert_eq!(updated["contact"]["name"], "Bridgeway Supply Inc");
    assert_eq!(updated["contact"]["ap_owner"], "payvy");

    // Public v1 API (`/api/v1/books/contacts`) exposes `ap_owner` on reads and
    // ignores `ap_owner` on create, patch, and external upsert.
    let (_v1_agent, v1_key) = fx
        .app
        .agent(fx.company, &fx.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let v1_req = |method: Method, path: &str, body: Option<Value>| {
        let state = fx.app.state.clone();
        let key = v1_key.clone();
        let path = path.to_owned();
        async move {
            let router = visibooks_server::router(state);
            let builder = Request::builder()
                .method(method)
                .uri(&path)
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json");
            let req_body = match body {
                Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
                None => Body::empty(),
            };
            let resp = router.oneshot(builder.body(req_body).unwrap()).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, parsed)
        }
    };

    // GET by id and by_external_id expose `ap_owner = "payvy"`.
    let (status, got) = v1_req(Method::GET, &format!("/api/v1/books/contacts/{ext_contact_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["data"]["ap_owner"], "payvy");

    let (status, got_ext) = v1_req(Method::GET, "/api/v1/books/contacts/by_external_id/v-ext-1", None).await;
    assert_eq!(status, StatusCode::OK, "{got_ext}");
    assert_eq!(got_ext["data"]["ap_owner"], "payvy");

    // PATCH with `ap_owner: "visibooks"` ignores `ap_owner` and keeps `"payvy"`.
    let (status, patched) = v1_req(
        Method::PATCH,
        &format!("/api/v1/books/contacts/{ext_contact_id}"),
        Some(json!({
            "contact": {
                "name": "Bridgeway Supply Co",
                "ap_owner": "visibooks"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["data"]["name"], "Bridgeway Supply Co");
    assert_eq!(patched["data"]["ap_owner"], "payvy");

    // PUT by_external with `ap_owner: "visibooks"` ignores `ap_owner` and keeps `"payvy"`.
    let (status, upserted) = v1_req(
        Method::PUT,
        "/api/v1/books/contacts/by_external/fieldops/v-ext-1",
        Some(json!({
            "contact": {
                "name": "Bridgeway Supply Group",
                "ap_owner": "visibooks"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{upserted}");
    assert_eq!(upserted["data"]["name"], "Bridgeway Supply Group");
    assert_eq!(upserted["data"]["ap_owner"], "payvy");

    // POST create with `ap_owner: "payvy"` ignores `ap_owner` and defaults to `"visibooks"`.
    let (status, posted) = v1_req(
        Method::POST,
        "/api/v1/books/contacts",
        Some(json!({
            "contact": {
                "name": "Oakwood Freight LLC",
                "contact_type": "vendor",
                "ap_owner": "payvy"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{posted}");
    assert_eq!(posted["data"]["ap_owner"], "visibooks");
}

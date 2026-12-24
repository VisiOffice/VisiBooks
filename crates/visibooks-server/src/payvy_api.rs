//! HTTP routes and Payvy wire-contract envelopes (`/api/v1/books/...`).
//!
//! This module contains ZERO business logic: every route authenticates the
//! bearer API key, translates HTTP parameters into a registered `payvy.*`
//! command input, invokes [`crate::commands::run`], and formats the Payvy
//! `{data}` / `{error: {code, message, details}}` response envelope.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::payvy::PayvyErrorCode;
use visibooks_domain::permissions::{AgentKeyAuthError, check_agent_key_active};
use visibooks_store::access;
use visibooks_store::payvy::is_pg_busy_anyhow;

use crate::commands::{self, CommandError, Mode};
use crate::{Actor, AppState, auth};

/// Cap on Payvy API request bodies (2 MiB, plenty for a 500-line bill).
const MAX_PAYVY_BODY_BYTES: usize = 2 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/books/bills/by_external/payvy/{external_id}",
            put(put_bill).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/bills/by_external/payvy/{external_id}/document_link",
            put(put_bill_document_link).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/bills/by_external/payvy/{external_id}/void",
            post(post_void_bill_by_external).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/payvy/bills/{id}/void",
            post(post_void_bill_by_id).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/vendor_payments/by_external/payvy/{external_id}",
            put(put_vendor_payment).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/vendor_payments/by_external/payvy/{external_id}/bank_reference",
            put(put_vendor_payment_bank_reference).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/vendor_payments/by_external/payvy/{external_id}/void",
            post(post_void_vendor_payment_by_external).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route(
            "/api/v1/books/payvy/vendor_payments/{id}/void",
            post(post_void_vendor_payment_by_id).layer(DefaultBodyLimit::max(MAX_PAYVY_BODY_BYTES)),
        )
        .route("/api/v1/books/accounts", get(get_accounts))
        .route("/api/v1/books/periods", get(get_periods))
        .route("/api/v1/books/contacts", get(get_contacts))
        .route("/api/v1/books/segments", get(get_segments))
}

fn api_error(status: StatusCode, code: &str, message: impl Into<String>, details: Value) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
                "details": details,
            }
        })),
    )
        .into_response()
}

fn payvy_code_error(code: PayvyErrorCode, message: impl Into<String>) -> Response {
    let status = StatusCode::from_u16(code.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    api_error(status, code.as_str(), message, json!({}))
}

fn map_command_error(err: &CommandError) -> Response {
    if let CommandError::Internal(inner) = err {
        if is_pg_busy_anyhow(inner) {
            return payvy_code_error(PayvyErrorCode::Busy, "Ledger is busy; retry the same request");
        }
        tracing::error!(error = ?inner, "payvy command failed");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Internal server error",
            json!({}),
        );
    }

    // Preserve explicit Payvy error codes emitted by `commands::payvy`.
    if let Some(payvy_code) = PayvyErrorCode::parse(err.code()) {
        return payvy_code_error(payvy_code, err.to_string());
    }

    match err {
        CommandError::NotFound(_) => payvy_code_error(PayvyErrorCode::NotFound, "Record not found"),
        CommandError::Invalid(msg) => payvy_code_error(PayvyErrorCode::ValidationError, msg.clone()),
        CommandError::Refused {
            code: "agents_paused", ..
        } => payvy_code_error(PayvyErrorCode::AgentsPaused, "Agent access is paused for this entity"),
        CommandError::Refused {
            code: "read_only_key", ..
        } => payvy_code_error(PayvyErrorCode::ScopeMissing, "API key is read-only"),
        CommandError::MutationNotAuthorized { decision } => {
            if decision.reason == "scope_missing" {
                payvy_code_error(PayvyErrorCode::ScopeMissing, "API key missing required write scope")
            } else {
                payvy_code_error(PayvyErrorCode::Forbidden, "Operation is not authorized for this key")
            }
        }
        CommandError::Forbidden(msg) => payvy_code_error(PayvyErrorCode::Forbidden, msg.clone()),
        CommandError::PersonOnly(_) => payvy_code_error(PayvyErrorCode::Forbidden, err.to_string()),
        CommandError::NotEntitled(msg) => payvy_code_error(PayvyErrorCode::Forbidden, msg.clone()),
        CommandError::EntitlementUnavailable | CommandError::OrganisationsUnavailable => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Service temporarily unavailable",
            json!({}),
        ),
        CommandError::Conflict(msg) | CommandError::ConflictWith { detail: msg, .. } => {
            payvy_code_error(PayvyErrorCode::Conflict, msg.clone())
        }
        CommandError::Refused { detail, .. } | CommandError::RefusedWith { detail, .. } => {
            payvy_code_error(PayvyErrorCode::ValidationError, detail.clone())
        }
        CommandError::Unknown(_) => payvy_code_error(PayvyErrorCode::NotFound, "Endpoint not found"),
        CommandError::NoChange(_) | CommandError::NeedsConfirmation(_) | CommandError::BadToken(_) => {
            payvy_code_error(PayvyErrorCode::Conflict, err.to_string())
        }
        CommandError::Internal(_) => unreachable!("handled above"),
    }
}

/// Bearer API-key authentication for the Payvy ledger API.
///
/// Accepts `Authorization: Bearer vbk_...` bound to a single company, and
/// optionally validates `X-Books-Entity-Id` (or `entity_id` query param)
/// against that bound company. Never echoes credentials in error responses.
struct PayvyAuth {
    actor: Actor,
    company_id: Uuid,
}

fn extract_entity_hint(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(h) = headers
        .get("x-books-entity-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(h.to_owned());
    }
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "entity_id" {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

impl FromRequestParts<AppState> for PayvyAuth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let unauthorized = || payvy_code_error(PayvyErrorCode::Unauthorized, "Valid Bearer API key required");

        let raw_key = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;

        if !raw_key.starts_with(auth::KEY_PREFIX) {
            return Err(unauthorized());
        }

        let now = (state.clock)();
        let mut tx = state
            .store
            .begin_unscoped()
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e)))?;

        let found = access::agent_key_by_hash(&mut tx, &auth::hash_key(raw_key))
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e)))?;

        let Some(key) = found else {
            tx.rollback().await.ok();
            return Err(unauthorized());
        };

        if let Err(auth_err) = check_agent_key_active(key.revoked_at, key.paused_at, key.expires_at, now) {
            tx.rollback().await.ok();
            return Err(match auth_err {
                AgentKeyAuthError::Revoked | AgentKeyAuthError::Expired => {
                    payvy_code_error(PayvyErrorCode::Unauthorized, "Invalid or expired API key")
                }
                AgentKeyAuthError::Paused => payvy_code_error(PayvyErrorCode::Forbidden, "API key is paused"),
            });
        }

        if let Some(entity_hint) = extract_entity_hint(&parts.headers, parts.uri.query()) {
            let matches_bound = Uuid::parse_str(&entity_hint).is_ok_and(|id| id == key.company_id);
            if !matches_bound {
                tx.rollback().await.ok();
                return Err(payvy_code_error(
                    PayvyErrorCode::EntityNotGranted,
                    "API key has no access to this entity",
                ));
            }
        }

        access::touch_agent_key_last_used(&mut tx, key.id, now)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e)))?;
        tx.commit()
            .await
            .map_err(|e| map_command_error(&CommandError::from(e)))?;

        Ok(PayvyAuth {
            company_id: key.company_id,
            actor: Actor::Agent {
                key_id: key.id,
                company_id: key.company_id,
                scopes: key.scopes,
                read_only: key.read_only,
            },
        })
    }
}

fn parse_json_body(bytes: &Bytes) -> Result<Value, Response> {
    serde_json::from_slice(bytes)
        .map_err(|_| payvy_code_error(PayvyErrorCode::ValidationError, "Request body must be valid JSON"))
}

// ── Bill write endpoints ──────────────────────────────────────────────────────

async fn put_bill(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_body(&bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(mut top) = body.as_object().cloned() else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Expected an object");
    };
    let Some(bill) = top.remove("bill") else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Missing required 'bill' payload");
    };
    if !top.is_empty() {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Unknown fields");
    }

    let input = json!({
        "external_id": external_id,
        "bill": bill,
    });

    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.post_bill",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => {
            let status = if v["created"].as_bool() == Some(true) {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(json!({ "data": v["data"] }))).into_response()
        }
        Err(e) => map_command_error(&e),
    }
}

async fn put_bill_document_link(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_body(&bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(mut top) = body.as_object().cloned() else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Expected an object");
    };
    let Some(link_val) = top.remove("document_link") else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "document_link is required");
    };
    if !top.is_empty() {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Unknown fields");
    }
    let Some(document_link) = link_val.as_str() else {
        return payvy_code_error(
            PayvyErrorCode::ValidationError,
            "Document link must use HTTPS without credentials",
        );
    };

    let input = json!({
        "external_id": external_id,
        "document_link": document_link,
    });

    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.set_bill_document_link",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

async fn post_void_bill_by_external(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
) -> Response {
    let input = json!({ "external_id": external_id });
    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.void_bill",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

async fn post_void_bill_by_id(State(state): State<AppState>, auth: PayvyAuth, Path(raw_id): Path<String>) -> Response {
    let Ok(bill_id) = Uuid::parse_str(&raw_id) else {
        return payvy_code_error(PayvyErrorCode::NotFound, "Record not found");
    };
    let input = json!({ "bill_id": bill_id });
    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.void_bill",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

// ── Cached catalog read endpoints ─────────────────────────────────────────────

fn parse_page_query(params: &HashMap<String, String>) -> Result<serde_json::Map<String, Value>, Response> {
    let mut input = serde_json::Map::new();
    if let Some(raw_limit) = params.get("limit").filter(|s| !s.is_empty()) {
        let n: i64 = raw_limit
            .parse()
            .map_err(|_| payvy_code_error(PayvyErrorCode::ValidationError, "limit must be an integer"))?;
        input.insert("limit".to_owned(), json!(n));
    }
    if let Some(raw_after) = params.get("after").filter(|s| !s.is_empty()) {
        let after = Uuid::parse_str(raw_after)
            .map_err(|_| payvy_code_error(PayvyErrorCode::ValidationError, "after must be a valid UUID"))?;
        input.insert("after".to_owned(), json!(after));
    }
    Ok(input)
}

async fn run_read(state: &AppState, auth: &PayvyAuth, command: &str, input: Value) -> Response {
    match commands::run(
        state,
        &auth.actor,
        auth.company_id,
        command,
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => map_command_error(&e),
    }
}

async fn get_accounts(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_accounts", input).await
}

async fn get_periods(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_periods", input).await
}

async fn get_contacts(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut input = match parse_page_query(&params) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(ct) = params.get("contact_type").filter(|s| !s.is_empty()) {
        input.insert("contact_type".to_owned(), json!(ct));
    }
    if let Some(email) = params.get("email").filter(|s| !s.is_empty()) {
        input.insert("email".to_owned(), json!(email));
    }
    if let Some(q) = params.get("q").filter(|s| !s.is_empty()) {
        input.insert("q".to_owned(), json!(q));
    }
    run_read(&state, &auth, "payvy.list_contacts", Value::Object(input)).await
}

async fn get_segments(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_segments", input).await
}

// ── Vendor payment write endpoints (#96) ──────────────────────────────────────

async fn put_vendor_payment(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_body(&bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(mut top) = body.as_object().cloned() else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Expected an object");
    };
    let Some(payment) = top.remove("payment") else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Missing required 'payment' payload");
    };
    if !top.is_empty() {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Unknown fields");
    }

    let input = json!({
        "external_id": external_id,
        "payment": payment,
    });

    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.post_vendor_payment",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => {
            let status = if v["created"].as_bool() == Some(true) {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(json!({ "data": v["data"] }))).into_response()
        }
        Err(e) => map_command_error(&e),
    }
}

async fn put_vendor_payment_bank_reference(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
    bytes: Bytes,
) -> Response {
    let body = match parse_json_body(&bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(mut top) = body.as_object().cloned() else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Expected an object");
    };
    let Some(ref_val) = top.remove("bank_reference") else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Bank reference is required");
    };
    if !top.is_empty() {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Unknown fields");
    }
    if ref_val.is_null() {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Bank reference is required");
    }
    let Some(bank_reference) = ref_val.as_str() else {
        return payvy_code_error(PayvyErrorCode::ValidationError, "Invalid text field");
    };

    let input = json!({
        "external_id": external_id,
        "bank_reference": bank_reference,
    });

    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.set_vendor_payment_bank_reference",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

async fn post_void_vendor_payment_by_external(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(external_id): Path<String>,
) -> Response {
    let input = json!({ "external_id": external_id });
    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.void_vendor_payment",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

async fn post_void_vendor_payment_by_id(
    State(state): State<AppState>,
    auth: PayvyAuth,
    Path(raw_id): Path<String>,
) -> Response {
    let Ok(vendor_payment_id) = Uuid::parse_str(&raw_id) else {
        return payvy_code_error(PayvyErrorCode::NotFound, "Record not found");
    };
    let input = json!({ "vendor_payment_id": vendor_payment_id });
    match commands::run(
        &state,
        &auth.actor,
        auth.company_id,
        "payvy.void_vendor_payment",
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["data"] }))).into_response(),
        Err(e) => map_command_error(&e),
    }
}

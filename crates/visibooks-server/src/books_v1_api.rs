//! Public v1 HTTP API for invoices, contacts, payments, and read-only catalogs
//! (`/api/v1/books/...`, Issue #84).
//!
//! Thin HTTP layer over commands in the registry: every route authenticates a
//! Bearer API key, enforces books setup (`BOOKS_NOT_SETUP`, 412), agents active
//! (`AGENTS_PAUSED`, 423), scopes (`read`/write), and editor role for writes,
//! translates HTTP payloads into registered command inputs, invokes
//! [`crate::commands::run`], and formats `{data}` / `{data, page}` /
//! `{error: {code, message, details}}` envelopes.
//!
//! Creates accept `Idempotency-Key` backed by the single `payvy_receipts` table
//! (`PayvyReceiptKind::HttpIdempotency` + [`visibooks_store::payvy::claim_receipt`]).
//! `PUT /api/v1/books/contacts/by_external/{source}/{external_id}` intentionally
//! bypasses the response cache because `(source, external_id)` is the natural
//! idempotency key and must always resolve against live contacts.

use std::collections::HashMap;
use std::future::Future;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::payvy::{PayvyReceiptKind, validate_idempotency_key};
use visibooks_domain::permissions::{self, AgentKeyAuthError, Permission, check_agent_key_active};
use visibooks_store::payvy::{self as payvy_store, ClaimOutcome, is_pg_busy_anyhow};
use visibooks_store::{access, invoices as invoices_store, payments as payments_store, settings};

use crate::commands::access_control;
use crate::commands::{self, CommandError, Mode};
use crate::{Actor, AppState, auth};

/// Cap on public v1 API request bodies (2 MiB).
const MAX_V1_BODY_BYTES: usize = 2 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        // Read-only catalog endpoints (shared with Payvy adapter cache).
        .route("/api/v1/books/accounts", get(get_accounts))
        .route("/api/v1/books/accounts/{id}", get(get_account))
        .route("/api/v1/books/periods", get(get_periods))
        .route("/api/v1/books/segments", get(get_segments))
        // Contacts (no legacy external_id-only `find_or_create` — use `PUT by_external/{source}/{id}`).
        .route("/api/v1/books/contacts", get(get_contacts).post(post_contact))
        .route(
            "/api/v1/books/contacts/by_external_id/{external_id}",
            get(get_contact_by_external_id),
        )
        .route(
            "/api/v1/books/contacts/by_external/{external_source}/{external_id}",
            put(put_contact_by_external),
        )
        .route(
            "/api/v1/books/contacts/{id}",
            get(get_contact).patch(patch_contact).put(patch_contact),
        )
        // Invoices
        .route("/api/v1/books/invoices", get(get_invoices).post(post_invoice_create))
        .route(
            "/api/v1/books/invoices/by_external_id/{external_id}",
            get(get_invoice_by_external_id),
        )
        .route(
            "/api/v1/books/invoices/{id}",
            get(get_invoice).patch(patch_invoice).put(patch_invoice),
        )
        .route("/api/v1/books/invoices/{id}/post_invoice", post(post_invoice_post))
        .route("/api/v1/books/invoices/{id}/void", post(post_invoice_void))
        // Invoice lines
        .route("/api/v1/books/invoices/{invoice_id}/lines", post(post_invoice_line))
        .route(
            "/api/v1/books/invoices/{invoice_id}/lines/{id}",
            patch(patch_invoice_line)
                .put(patch_invoice_line)
                .delete(delete_invoice_line),
        )
        // Payments
        .route("/api/v1/books/payments", get(get_payments).post(post_payment))
        .route(
            "/api/v1/books/payments/by_external_id/{external_id}",
            get(get_payment_by_external_id),
        )
        .route("/api/v1/books/payments/{id}", get(get_payment))
        .route("/api/v1/books/payments/{id}/apply", post(post_payment_apply))
        .route("/api/v1/books/payments/{id}/void", post(post_payment_void))
        .layer(DefaultBodyLimit::max(MAX_V1_BODY_BYTES))
}

// ── Error envelopes ───────────────────────────────────────────────────────────

fn api_error_json(status: StatusCode, code: &str, message: impl Into<String>, details: Value) -> (StatusCode, Value) {
    (
        status,
        json!({
            "error": {
                "code": code,
                "message": message.into(),
                "details": details,
            }
        }),
    )
}

fn api_error(status: StatusCode, code: &str, message: impl Into<String>, details: Value) -> Response {
    let (s, v) = api_error_json(status, code, message, details);
    (s, Json(v)).into_response()
}

fn validation_error_json(message: impl Into<String>) -> (StatusCode, Value) {
    let msg = message.into();
    api_error_json(
        StatusCode::UNPROCESSABLE_ENTITY,
        "VALIDATION_ERROR",
        msg.clone(),
        json!({ "errors": [msg] }),
    )
}

fn validation_error(message: impl Into<String>) -> Response {
    let (s, v) = validation_error_json(message);
    (s, Json(v)).into_response()
}

#[derive(Clone, Copy)]
enum ErrorContext {
    Default,
    PostInvoice,
    VoidInvoice,
    ApplyPayment,
    VoidPayment,
}

fn map_command_error_json(err: &CommandError, ctx: ErrorContext) -> (StatusCode, Value) {
    if let CommandError::Internal(inner) = err {
        if is_pg_busy_anyhow(inner) {
            return api_error_json(
                StatusCode::CONFLICT,
                "BUSY",
                "Ledger is busy; retry the same request",
                json!({}),
            );
        }
        tracing::error!(error = ?inner, "v1 books API command failed");
        return api_error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Internal server error",
            json!({}),
        );
    }

    match err.code() {
        "agents_paused" | "AGENTS_PAUSED" => {
            return api_error_json(
                StatusCode::LOCKED,
                "AGENTS_PAUSED",
                "Agent access is paused for this entity",
                json!({}),
            );
        }
        "read_only_key" => {
            return api_error_json(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                "API key is read-only",
                json!({}),
            );
        }
        "CONTACT_TYPE_REQUIRED" => {
            return api_error_json(
                StatusCode::UNPROCESSABLE_ENTITY,
                "CONTACT_TYPE_REQUIRED",
                err.to_string(),
                json!({}),
            );
        }
        "EXTERNAL_ID_TAKEN" | "duplicate_external_id" => {
            return api_error_json(StatusCode::CONFLICT, "EXTERNAL_ID_TAKEN", err.to_string(), json!({}));
        }
        "invoice_not_draft" => {
            return api_error_json(
                StatusCode::CONFLICT,
                "INVOICE_NOT_DRAFT",
                "Only draft invoices can be modified",
                json!({}),
            );
        }
        "invoice_not_posted" if matches!(ctx, ErrorContext::VoidInvoice) => {
            return api_error_json(
                StatusCode::CONFLICT,
                "INVOICE_IMMUTABLE",
                "Only posted invoices can be voided",
                json!({}),
            );
        }
        "invoice_has_payments" | "invoice_has_credits" if matches!(ctx, ErrorContext::VoidInvoice) => {
            return api_error_json(StatusCode::CONFLICT, "INVOICE_HAS_PAYMENTS", err.to_string(), json!({}));
        }
        "period_closed" | "period_locked" | "period_not_open" => {
            return api_error_json(StatusCode::CONFLICT, "PERIOD_CLOSED", err.to_string(), json!({}));
        }
        "OVER_APPLIED" | "EXCEEDS_INVOICE_BALANCE" => {
            return api_error_json(StatusCode::CONFLICT, "PAYMENT_OVER_APPLIED", err.to_string(), json!({}));
        }
        "payment_already_void" if matches!(ctx, ErrorContext::VoidPayment) => {
            return api_error_json(
                StatusCode::CONFLICT,
                "VALIDATION_ERROR",
                "Payment is already void",
                json!({}),
            );
        }
        _ => {}
    }

    match err {
        CommandError::NotFound(_) => api_error_json(StatusCode::NOT_FOUND, "NOT_FOUND", "Record not found", json!({})),
        CommandError::Invalid(msg) => validation_error_json(msg.clone()),
        CommandError::MutationNotAuthorized { decision } => {
            if decision.reason == "scope_missing" {
                api_error_json(
                    StatusCode::FORBIDDEN,
                    "SCOPE_MISSING",
                    "API key missing required scope",
                    json!({}),
                )
            } else {
                api_error_json(
                    StatusCode::FORBIDDEN,
                    "FORBIDDEN",
                    "Operation is not authorized for this key",
                    json!({}),
                )
            }
        }
        CommandError::Forbidden(msg) | CommandError::NotEntitled(msg) => {
            api_error_json(StatusCode::FORBIDDEN, "FORBIDDEN", msg.clone(), json!({}))
        }
        CommandError::PersonOnly(_) => api_error_json(StatusCode::FORBIDDEN, "FORBIDDEN", err.to_string(), json!({})),
        CommandError::EntitlementUnavailable | CommandError::OrganisationsUnavailable => api_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Service temporarily unavailable",
            json!({}),
        ),
        CommandError::Conflict(msg) | CommandError::ConflictWith { detail: msg, .. } => {
            api_error_json(StatusCode::CONFLICT, "CONFLICT", msg.clone(), json!({}))
        }
        CommandError::Refused { detail, .. } | CommandError::RefusedWith { detail, .. } => match ctx {
            ErrorContext::ApplyPayment | ErrorContext::VoidPayment => api_error_json(
                StatusCode::CONFLICT,
                "VALIDATION_ERROR",
                detail.clone(),
                json!({ "errors": [detail] }),
            ),
            ErrorContext::PostInvoice | ErrorContext::VoidInvoice | ErrorContext::Default => {
                validation_error_json(detail.clone())
            }
        },
        CommandError::Unknown(_) => api_error_json(StatusCode::NOT_FOUND, "NOT_FOUND", "Endpoint not found", json!({})),
        CommandError::NoChange(_) | CommandError::NeedsConfirmation(_) | CommandError::BadToken(_) => {
            api_error_json(StatusCode::CONFLICT, "CONFLICT", err.to_string(), json!({}))
        }
        CommandError::Internal(_) => unreachable!("handled above"),
    }
}

fn map_command_error(err: &CommandError, ctx: ErrorContext) -> Response {
    let (status, body) = map_command_error_json(err, ctx);
    (status, Json(body)).into_response()
}

// ── API-key-only auth + books setup + agents active extractor ─────────────────

struct V1Auth {
    actor: Actor,
    company_id: Uuid,
    created_by: Uuid,
    scopes: Vec<Permission>,
    read_only: bool,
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

impl FromRequestParts<AppState> for V1Auth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let unauthorized = || {
            api_error(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "Valid Bearer API key required",
                json!({}),
            )
        };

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
            .map_err(|e| map_command_error(&CommandError::Internal(e), ErrorContext::Default))?;

        let found = access::agent_key_by_hash(&mut tx, &auth::hash_key(raw_key))
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e), ErrorContext::Default))?;

        let Some(key) = found else {
            tx.rollback().await.ok();
            return Err(unauthorized());
        };

        if let Err(auth_err) = check_agent_key_active(key.revoked_at, key.paused_at, key.expires_at, now) {
            tx.rollback().await.ok();
            return Err(match auth_err {
                AgentKeyAuthError::Revoked | AgentKeyAuthError::Expired => api_error(
                    StatusCode::UNAUTHORIZED,
                    "UNAUTHORIZED",
                    "Invalid or expired API key",
                    json!({}),
                ),
                AgentKeyAuthError::Paused => {
                    api_error(StatusCode::FORBIDDEN, "FORBIDDEN", "API key is paused", json!({}))
                }
            });
        }

        if let Some(entity_hint) = extract_entity_hint(&parts.headers, parts.uri.query()) {
            let matches_bound = Uuid::parse_str(&entity_hint).is_ok_and(|id| id == key.company_id);
            if !matches_bound {
                tx.rollback().await.ok();
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "ENTITY_NOT_GRANTED",
                    "API key has no access to this entity",
                    json!({}),
                ));
            }
        }

        access::touch_agent_key_last_used(&mut tx, key.id, now)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e), ErrorContext::Default))?;
        tx.commit()
            .await
            .map_err(|e| map_command_error(&CommandError::from(e), ErrorContext::Default))?;

        // Every /api/v1/books call requires books set up (BOOKS_NOT_SETUP, 412)
        // and agents active (AGENTS_PAUSED, 423).
        let mut scoped_tx = state
            .store
            .begin(key.company_id)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e), ErrorContext::Default))?;
        let company_settings = settings::get(&mut scoped_tx, key.company_id)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e), ErrorContext::Default))?;
        scoped_tx.rollback().await.ok();

        let Some(cs) = company_settings.filter(|s| s.ledger_start_date.is_some()) else {
            return Err(api_error(
                StatusCode::PRECONDITION_FAILED,
                "BOOKS_NOT_SETUP",
                "Books is not set up for this entity",
                json!({}),
            ));
        };

        if cs.agents_paused {
            return Err(api_error(
                StatusCode::LOCKED,
                "AGENTS_PAUSED",
                "Agent access is paused for this entity",
                json!({}),
            ));
        }

        Ok(V1Auth {
            company_id: key.company_id,
            created_by: key.created_by,
            read_only: key.read_only,
            scopes: key.scopes.clone(),
            actor: Actor::Agent {
                key_id: key.id,
                company_id: key.company_id,
                scopes: key.scopes,
                read_only: key.read_only,
            },
        })
    }
}

impl V1Auth {
    fn require_read(&self) -> Result<(), Response> {
        if !permissions::scopes_allow(&self.scopes, Permission::Read) {
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                "API key missing required scope: read",
                json!({}),
            ));
        }
        Ok(())
    }

    async fn require_write(&self, state: &AppState, required: Permission) -> Result<(), Response> {
        if self.read_only {
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                "API key is read-only",
                json!({}),
            ));
        }
        if !permissions::scopes_allow(&self.scopes, required) {
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                format!("API key missing required write scope ({})", required.as_str()),
                json!({}),
            ));
        }
        let now = (state.clock)();
        let role = access_control::resolve_person_role_for_dispatch(state, self.company_id, self.created_by, now)
            .await
            .map_err(|e| map_command_error(&e, ErrorContext::Default))?;
        if !role.is_some_and(|r| permissions::role_allows(r, Permission::Post)) {
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "Insufficient company role for write operations",
                json!({}),
            ));
        }
        Ok(())
    }
}

// ── Idempotency-Key wrapper (reusing `payvy_receipts`) ────────────────────────

fn extract_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Response> {
    let Some(raw) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| validation_error("Idempotency-Key must be valid UTF-8"))?;
    if s.trim().is_empty() {
        return Ok(None);
    }
    let validated = validate_idempotency_key(s).map_err(|r| validation_error(r.message))?;
    Ok(Some(validated.to_owned()))
}

fn json_text_response(status: StatusCode, body: String) -> Response {
    let mut resp = (status, body).into_response();
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

/// Wraps a create endpoint in `Idempotency-Key` semantics using the shared
/// `payvy_receipts` table (`PayvyReceiptKind::HttpIdempotency`) and
/// [`payvy_store::claim_receipt`].
///
/// - Same `(company_id, key)` + same raw body SHA-256 -> replays exact cached
///   status and JSON body without re-executing the command.
/// - Same `(company_id, key)` + different body -> `409 IDEMPOTENCY_KEY_REUSE_MISMATCH`.
/// - 5xx responses -> rollback claim transaction; NEVER cached.
async fn with_idempotency<F, Fut>(
    state: &AppState,
    company_id: Uuid,
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    raw_body: &Bytes,
    action: F,
) -> Response
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = (StatusCode, Value)>,
{
    let key = match extract_idempotency_key(headers) {
        Ok(Some(k)) => k,
        Ok(None) => {
            let (status, value) = action().await;
            return (status, Json(value)).into_response();
        }
        Err(resp) => return resp,
    };

    let body_hash = hex::encode(Sha256::digest(raw_body));
    let now = (state.clock)();

    let mut receipt_tx = match state.store.begin(company_id).await {
        Ok(tx) => tx,
        Err(e) => return map_command_error(&CommandError::Internal(e), ErrorContext::Default),
    };

    let claimed = match payvy_store::claim_receipt(
        &mut receipt_tx,
        company_id,
        PayvyReceiptKind::HttpIdempotency,
        &key,
        &body_hash,
        now,
    )
    .await
    {
        Ok(ClaimOutcome::Claimed(receipt)) => receipt,
        Ok(ClaimOutcome::Replay(existing)) => {
            receipt_tx.rollback().await.ok();
            if let (Some(code), Some(body)) = (existing.response_status, existing.response_body) {
                let status = StatusCode::from_u16(code as u16).unwrap_or(StatusCode::OK);
                return json_text_response(status, body);
            }
            return api_error(
                StatusCode::CONFLICT,
                "CONFLICT",
                "Idempotency receipt is incomplete; retry with a new key",
                json!({}),
            );
        }
        Ok(ClaimOutcome::BodyMismatch { .. }) => {
            receipt_tx.rollback().await.ok();
            return api_error(
                StatusCode::CONFLICT,
                "IDEMPOTENCY_KEY_REUSE_MISMATCH",
                "Idempotency key already used with a different request body",
                json!({}),
            );
        }
        Err(payvy_store::PayvyStoreError::Busy) => {
            receipt_tx.rollback().await.ok();
            return api_error(
                StatusCode::CONFLICT,
                "BUSY",
                "Ledger is busy; retry the same request",
                json!({}),
            );
        }
        Err(e) => {
            receipt_tx.rollback().await.ok();
            tracing::error!(error = ?e, "idempotency receipt claim failed");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Internal server error",
                json!({}),
            );
        }
    };

    let (status, value) = action().await;

    // 5xx responses are NEVER cached: drop the uncommitted claim cleanly.
    if status.as_u16() >= 500 {
        receipt_tx.rollback().await.ok();
        return (status, Json(value)).into_response();
    }

    let body_text = match serde_json::to_string(&value) {
        Ok(s) => s,
        Err(e) => {
            receipt_tx.rollback().await.ok();
            tracing::error!(error = ?e, "failed to serialize idempotent response");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Internal server error",
                json!({}),
            );
        }
    };

    if let Err(e) = payvy_store::attach_http_response(
        &mut receipt_tx,
        claimed.id,
        method.as_str(),
        path,
        status.as_u16(),
        &body_text,
        now,
    )
    .await
    {
        receipt_tx.rollback().await.ok();
        tracing::error!(error = ?e, "failed to attach idempotent response");
        // The underlying command already committed; still return the response.
        return json_text_response(status, body_text);
    }

    if let Err(e) = receipt_tx.commit().await {
        tracing::error!(error = ?e, "failed to commit idempotency receipt");
    }

    json_text_response(status, body_text)
}

// ── Shared query / body parsing helpers ───────────────────────────────────────

fn parse_json_body(bytes: &Bytes) -> Result<Value, (StatusCode, Value)> {
    serde_json::from_slice(bytes).map_err(|_| validation_error_json("Request body must be valid JSON"))
}

fn parse_page_query(params: &HashMap<String, String>) -> Result<Map<String, Value>, Response> {
    let mut input = Map::new();
    if let Some(raw_limit) = params.get("limit").filter(|s| !s.is_empty()) {
        let n: i64 = raw_limit
            .parse()
            .map_err(|_| validation_error("limit must be an integer"))?;
        input.insert("limit".to_owned(), json!(n));
    }
    if let Some(raw_after) = params.get("after").filter(|s| !s.is_empty()) {
        let after = Uuid::parse_str(raw_after).map_err(|_| validation_error("after must be a valid UUID"))?;
        input.insert("after".to_owned(), json!(after));
    }
    Ok(input)
}

fn parse_uuid_path(raw: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw).map_err(|_| api_error(StatusCode::NOT_FOUND, "NOT_FOUND", "Record not found", json!({})))
}

async fn run_cmd(state: &AppState, auth: &V1Auth, command: &str, input: Value) -> Result<Value, CommandError> {
    commands::run(
        state,
        &auth.actor,
        auth.company_id,
        command,
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
}

async fn run_read(state: &AppState, auth: &V1Auth, command: &str, input: Value) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    match run_cmd(state, auth, command, input).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

/// Converts a JSON string or finite JSON number quantity into a decimal string
/// accepted by `visibooks_domain::invoice::Quantity`.
fn normalize_quantity_value(val: &Value) -> Result<String, (StatusCode, Value)> {
    match val {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.to_string())
            } else if let Some(u) = n.as_u64() {
                Ok(u.to_string())
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(validation_error_json("quantity must be a finite number"));
                }
                let formatted = format!("{f:.4}");
                let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
                Ok(trimmed.to_owned())
            } else {
                Err(validation_error_json("invalid quantity"))
            }
        }
        _ => Err(validation_error_json("quantity must be a string or number")),
    }
}

fn is_truthy_destroy(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "TRUE"),
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    }
}

// ── Wire serializers ──────────────────────────────────────────────────────────

fn serialize_contact_v1(c: &Value) -> Value {
    // SEAM(#97): Include `ap_owner` here once #97 adds AP ownership to contacts.
    json!({
        "id": c["id"],
        "external_id": c["external_id"],
        "external_source": c["source"],
        "archived": !c["archived_at"].is_null(),
        "name": c["name"],
        "email": c["email"],
        "phone": c["phone"],
        "contact_type": c["contact_type"],
        "billing_address": c["billing_address"],
        "tax_id": c["tax_id"],
        "is_1099_eligible": c["is_1099_eligible"],
        "default_expense_account_id": c["default_expense_account_id"],
        "created_at": c["created_at"],
        "updated_at": c["updated_at"],
    })
}

fn serialize_invoice_line_v1(l: &Value) -> Value {
    json!({
        "id": l["id"],
        "external_id": l["external_id"],
        "position": l["position"],
        "description": l["description"],
        "quantity": l["quantity"],
        "unit_price_cents": l["unit_price_cents"],
        "amount_cents": l["amount_cents"],
        "service_id": l["service_id"],
        "revenue_account_id": l["revenue_account_id"],
        "tax_rate_id": l["tax_rate_id"],
        "tax_amount_cents": l["tax_amount_cents"],
    })
}

async fn enrich_invoice_detail_v1(
    state: &AppState,
    company_id: Uuid,
    inv: &Value,
) -> Result<Value, (StatusCode, Value)> {
    let inv_id = inv["id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| {
            api_error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Internal server error",
                json!({}),
            )
        })?;
    let contact_id = inv["contact_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| {
            api_error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Internal server error",
                json!({}),
            )
        })?;

    let mut tx = state
        .store
        .begin(company_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    let ext_row = invoices_store::get_by_id_with_contact_ext(&mut tx, inv_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    let apps = payments_store::list_active_applications_for_invoice(&mut tx, inv_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    let pending_map = payments_store::pending_stripe_payment_cents_for_contacts(&mut tx, &[contact_id])
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    tx.rollback().await.ok();

    let contact_external_id = ext_row.as_ref().and_then(|r| r.contact_external_id.clone());
    let pending = pending_map.get(&contact_id).copied().unwrap_or(Cents::ZERO);

    let lines: Vec<Value> = inv["lines"]
        .as_array()
        .map(|arr| arr.iter().map(serialize_invoice_line_v1).collect())
        .unwrap_or_default();

    let payment_applications: Vec<Value> = apps
        .into_iter()
        .map(|a| {
            json!({
                "id": a.id,
                "payment_id": a.payment_id,
                "payment_external_id": a.payment_external_id,
                "amount_cents": a.amount_cents,
                "payment_received_at": a.payment_received_at,
            })
        })
        .collect();

    Ok(json!({
        "id": inv["id"],
        "external_id": inv["external_id"],
        "external_source": inv["source"],
        "invoice_number": inv["invoice_number"],
        "status": inv["status"],
        "contact_id": inv["contact_id"],
        "contact_external_id": contact_external_id,
        "contact_name": inv["contact_name"],
        "issue_date": inv["issue_date"],
        "due_date": inv["due_date"],
        "currency": inv["currency"],
        "subtotal_cents": inv["subtotal_cents"],
        "discount_cents": inv["discount_cents"],
        "tax_cents": inv["tax_cents"],
        "total_cents": inv["total_cents"],
        "amount_paid_cents": inv["amount_paid_cents"],
        "balance_due_cents": inv["balance_due_cents"],
        "pending_payment_cents": pending,
        "notes": inv["notes"],
        "posted_at": inv["posted_at"],
        "voided_at": inv["voided_at"],
        "created_at": inv["created_at"],
        "updated_at": inv["updated_at"],
        "invoice_lines": lines,
        "payment_applications": payment_applications,
    }))
}

async fn enrich_payment_detail_v1(
    state: &AppState,
    company_id: Uuid,
    pay: &Value,
) -> Result<Value, (StatusCode, Value)> {
    let pay_id = pay["id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| {
            api_error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Internal server error",
                json!({}),
            )
        })?;

    let mut tx = state
        .store
        .begin(company_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    let ext_row = payments_store::get_by_id_with_contact_ext(&mut tx, pay_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    let apps = payments_store::list_active_applications_with_invoice_external_for_payment(&mut tx, pay_id)
        .await
        .map_err(|e| map_command_error_json(&CommandError::Internal(e), ErrorContext::Default))?;
    tx.rollback().await.ok();

    let contact_external_id = ext_row.as_ref().and_then(|r| r.contact_external_id.clone());
    let applications: Vec<Value> = apps
        .into_iter()
        .map(|a| {
            json!({
                "id": a.application.id,
                "invoice_id": a.application.invoice_id,
                "invoice_external_id": a.invoice_external_id,
                "invoice_number": a.invoice_number,
                "amount_cents": a.application.amount_cents,
            })
        })
        .collect();

    Ok(json!({
        "id": pay["id"],
        "external_id": pay["external_id"],
        "external_source": pay["external_source"],
        "contact_id": pay["contact_id"],
        "contact_external_id": contact_external_id,
        "contact_name": pay["contact_name"],
        "payment_reference": pay["payment_reference"],
        "method": pay["method"],
        "received_at": pay["received_at"],
        "currency": pay["currency"],
        "amount_cents": pay["amount_cents"],
        "gross_amount_cents": pay["gross_amount_cents"],
        "fee_cents": pay["fee_cents"],
        "fee_description": pay["fee_description"],
        "unapplied_cents": pay["unapplied_cents"],
        "status": pay["status"],
        "notes": pay["notes"],
        "journal_entry_id": pay["journal_entry_id"],
        "created_at": pay["created_at"],
        "updated_at": pay["updated_at"],
        "applications": applications,
    }))
}

// ── Accounts, Periods, Segments (read-only) ───────────────────────────────────

async fn get_accounts(
    State(state): State<AppState>,
    auth: V1Auth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_accounts", input).await
}

async fn get_account(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let acct_resp = match run_cmd(&state, &auth, "account.get", json!({ "id": id })).await {
        Ok(v) => v,
        Err(e) => return map_command_error(&e, ErrorContext::Default),
    };
    let reqs_resp = match run_cmd(&state, &auth, "segment_requirement.list", json!({ "account_id": id })).await {
        Ok(v) => v,
        Err(e) => return map_command_error(&e, ErrorContext::Default),
    };

    let mut req_ids: Vec<String> = reqs_resp["requirements"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r["segment_type_id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    req_ids.sort();
    req_ids.dedup();

    let a = &acct_resp["account"];
    (
        StatusCode::OK,
        Json(json!({
            "data": {
                "id": a["id"],
                "number": a["number"],
                "name": a["name"],
                "account_type": a["account_type"],
                "sub_type": a["sub_type"],
                "normal_balance": a["normal_balance"],
                "active": a["active"],
                "required_segment_type_ids": req_ids,
            }
        })),
    )
        .into_response()
}

async fn get_periods(
    State(state): State<AppState>,
    auth: V1Auth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_periods", input).await
}

async fn get_segments(
    State(state): State<AppState>,
    auth: V1Auth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let input = match parse_page_query(&params) {
        Ok(m) => Value::Object(m),
        Err(resp) => return resp,
    };
    run_read(&state, &auth, "payvy.list_segments", input).await
}

// ── Contacts endpoints ────────────────────────────────────────────────────────

async fn get_contacts(
    State(state): State<AppState>,
    auth: V1Auth,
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

async fn get_contact(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "contact.get", json!({ "id": id })).await {
        Ok(v) => (
            StatusCode::OK,
            Json(json!({ "data": serialize_contact_v1(&v["contact"]) })),
        )
            .into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn get_contact_by_external_id(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(external_id): Path<String>,
) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    match run_cmd(
        &state,
        &auth,
        "contact.get_by_external_id",
        json!({ "external_id": external_id }),
    )
    .await
    {
        Ok(v) => (
            StatusCode::OK,
            Json(json!({ "data": serialize_contact_v1(&v["contact"]) })),
        )
            .into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

fn extract_contact_payload(bytes: &Bytes) -> Result<Map<String, Value>, (StatusCode, Value)> {
    let body = parse_json_body(bytes)?;
    let Some(mut top) = body.as_object().cloned() else {
        return Err(validation_error_json("Request body must be a JSON object"));
    };
    let Some(contact_val) = top.remove("contact") else {
        return Err(validation_error_json("Missing required 'contact' payload"));
    };
    let Some(obj) = contact_val.as_object() else {
        return Err(validation_error_json("'contact' must be a JSON object"));
    };
    Ok(obj.clone())
}

fn map_contact_fields_for_command(
    raw: Map<String, Value>,
    allow_external: bool,
    allow_contact_type: bool,
) -> Result<Map<String, Value>, (StatusCode, Value)> {
    const ALLOWED: &[&str] = &[
        "name",
        "email",
        "email_recipients",
        "phone",
        "contact_type",
        "external_id",
        "external_source",
        "source",
        "tax_id",
        "is_1099_eligible",
        "default_expense_account_id",
        "billing_address",
    ];
    let mut out = Map::new();
    for (k, v) in raw {
        if !ALLOWED.contains(&k.as_str()) {
            continue; // Rails strong parameters silently ignore unpermitted fields.
        }
        match k.as_str() {
            "external_source" | "source" => {
                if allow_external {
                    out.insert("source".to_owned(), v);
                }
            }
            "external_id" => {
                if allow_external {
                    out.insert("external_id".to_owned(), v);
                }
            }
            "contact_type" => {
                if allow_contact_type {
                    out.insert("contact_type".to_owned(), v);
                }
            }
            _ => {
                out.insert(k, v);
            }
        }
    }
    Ok(out)
}

async fn post_contact(State(state): State<AppState>, auth: V1Auth, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    with_idempotency(
        &state,
        auth.company_id,
        &headers,
        &Method::POST,
        "/api/v1/books/contacts",
        &bytes,
        || async {
            let raw = match extract_contact_payload(&bytes) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let input = match map_contact_fields_for_command(raw, true, true) {
                Ok(m) => m,
                Err(e) => return e,
            };
            match run_cmd(&state, &auth, "contact.create", Value::Object(input)).await {
                Ok(v) => (
                    StatusCode::CREATED,
                    json!({ "data": serialize_contact_v1(&v["contact"]) }),
                ),
                Err(e) => map_command_error_json(&e, ErrorContext::Default),
            }
        },
    )
    .await
}

async fn patch_contact(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(raw_id): Path<String>,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match extract_contact_payload(&bytes) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    let mut input = match map_contact_fields_for_command(raw, true, true) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    input.insert("id".to_owned(), json!(id));

    match run_cmd(&state, &auth, "contact.update", Value::Object(input)).await {
        Ok(v) => (
            StatusCode::OK,
            Json(json!({ "data": serialize_contact_v1(&v["contact"]) })),
        )
            .into_response(),
        Err(CommandError::NoChange(_)) => {
            // REST PATCH with unchanged attributes returns 200 OK with current state.
            match run_cmd(&state, &auth, "contact.get", json!({ "id": id })).await {
                Ok(v) => (
                    StatusCode::OK,
                    Json(json!({ "data": serialize_contact_v1(&v["contact"]) })),
                )
                    .into_response(),
                Err(e) => map_command_error(&e, ErrorContext::Default),
            }
        }
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

/// Natural-key upsert `PUT /api/v1/books/contacts/by_external/{source}/{external_id}`.
///
/// Deliberately NOT wrapped in `with_idempotency`: `(source, external_id)` is
/// the natural key and must always resolve against live contacts.
async fn put_contact_by_external(
    State(state): State<AppState>,
    auth: V1Auth,
    Path((external_source, external_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let raw = match extract_contact_payload(&bytes) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    let mut input = match map_contact_fields_for_command(raw, false, true) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    // Blank contact_type string normalizes to null so CONTACT_TYPE_REQUIRED triggers on create.
    if let Some(Value::String(s)) = input.get("contact_type")
        && s.trim().is_empty()
    {
        input.insert("contact_type".to_owned(), Value::Null);
    }
    input.insert("external_source".to_owned(), json!(external_source));
    input.insert("external_id".to_owned(), json!(external_id));

    match run_cmd(&state, &auth, "contact.upsert_by_external", Value::Object(input)).await {
        Ok(v) => {
            let created = v["created"].as_bool() == Some(true);
            let status = if created { StatusCode::CREATED } else { StatusCode::OK };
            (
                status,
                Json(json!({
                    "data": serialize_contact_v1(&v["contact"]),
                    "created": created,
                })),
            )
                .into_response()
        }
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

// ── Invoices endpoints ────────────────────────────────────────────────────────

async fn get_invoices(
    State(state): State<AppState>,
    auth: V1Auth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut input = match parse_page_query(&params) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(status) = params.get("status").filter(|s| !s.is_empty()) {
        input.insert("status".to_owned(), json!(status));
    }
    if let Some(raw_cid) = params.get("contact_id").filter(|s| !s.is_empty()) {
        let cid = match Uuid::parse_str(raw_cid) {
            Ok(id) => id,
            Err(_) => return validation_error("contact_id must be a valid UUID"),
        };
        input.insert("contact_id".to_owned(), json!(cid));
    }
    if let Some(num) = params.get("invoice_number").filter(|s| !s.is_empty()) {
        input.insert("invoice_number".to_owned(), json!(num));
    }
    if let Some(from) = params.get("from").filter(|s| !s.is_empty()) {
        input.insert("from".to_owned(), json!(from));
    }
    if let Some(to) = params.get("to").filter(|s| !s.is_empty()) {
        input.insert("to".to_owned(), json!(to));
    }
    if let Some(q) = params.get("q").filter(|s| !s.is_empty()) {
        input.insert("q".to_owned(), json!(q));
    }
    run_read(&state, &auth, "invoice.list_page", Value::Object(input)).await
}

async fn get_invoice(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "invoice.get", json!({ "id": id })).await {
        Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn get_invoice_by_external_id(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(external_id): Path<String>,
) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    match run_cmd(
        &state,
        &auth,
        "invoice.get_by_external_id",
        json!({ "external_id": external_id }),
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["invoice"] }))).into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

fn translate_invoice_line_obj(obj: &Map<String, Value>) -> Result<Value, (StatusCode, Value)> {
    const ALLOWED: &[&str] = &[
        "description",
        "quantity",
        "unit_price_cents",
        "position",
        "service_id",
        "tax_rate_id",
        "revenue_account_id",
        "segment_id",
        "source",
        "external_source",
        "external_id",
    ];
    let mut out = Map::new();
    for (k, v) in obj {
        if !ALLOWED.contains(&k.as_str()) {
            continue;
        }
        match k.as_str() {
            "quantity" => {
                if !v.is_null() {
                    out.insert("quantity".to_owned(), Value::String(normalize_quantity_value(v)?));
                }
            }
            "external_source" | "source" => {
                out.insert("source".to_owned(), v.clone());
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(Value::Object(out))
}

fn extract_invoice_object(bytes: &Bytes) -> Result<Map<String, Value>, (StatusCode, Value)> {
    let body = parse_json_body(bytes)?;
    let Some(mut top) = body.as_object().cloned() else {
        return Err(validation_error_json("Request body must be a JSON object"));
    };
    let Some(inv_val) = top.remove("invoice") else {
        return Err(validation_error_json("Missing required 'invoice' payload"));
    };
    let Some(obj) = inv_val.as_object() else {
        return Err(validation_error_json("'invoice' must be a JSON object"));
    };
    Ok(obj.clone())
}

fn map_invoice_header_fields(raw: &Map<String, Value>) -> Result<Map<String, Value>, (StatusCode, Value)> {
    const ALLOWED: &[&str] = &[
        "contact_id",
        "invoice_number",
        "issue_date",
        "due_date",
        "currency",
        "default_tax_rate_id",
        "discount_cents",
        "notes",
        "reminder_policy_id",
        "source",
        "external_source",
        "external_id",
    ];
    let mut out = Map::new();
    for (k, v) in raw {
        if !ALLOWED.contains(&k.as_str()) {
            continue;
        }
        match k.as_str() {
            "external_source" | "source" => {
                out.insert("source".to_owned(), v.clone());
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(out)
}

async fn post_invoice_create(
    State(state): State<AppState>,
    auth: V1Auth,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    with_idempotency(
        &state,
        auth.company_id,
        &headers,
        &Method::POST,
        "/api/v1/books/invoices",
        &bytes,
        || async {
            let raw = match extract_invoice_object(&bytes) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let mut input = match map_invoice_header_fields(&raw) {
                Ok(m) => m,
                Err(e) => return e,
            };

            let raw_lines = match (raw.get("invoice_lines_attributes"), raw.get("lines")) {
                (Some(_), Some(_)) => {
                    return validation_error_json("Provide either invoice_lines_attributes or lines, not both");
                }
                (Some(v), None) | (None, Some(v)) => Some(v),
                (None, None) => None,
            };
            if let Some(lines_val) = raw_lines {
                let Some(arr) = lines_val.as_array() else {
                    return validation_error_json("invoice lines must be an array");
                };
                let mut mapped = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(obj) = item.as_object() else {
                        return validation_error_json("each invoice line must be a JSON object");
                    };
                    if is_truthy_destroy(obj.get("_destroy")) {
                        continue;
                    }
                    match translate_invoice_line_obj(obj) {
                        Ok(l) => mapped.push(l),
                        Err(e) => return e,
                    }
                }
                input.insert("lines".to_owned(), Value::Array(mapped));
            }

            match run_cmd(&state, &auth, "invoice.create", Value::Object(input)).await {
                Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
                    Ok(data) => (StatusCode::CREATED, json!({ "data": data })),
                    Err(e) => e,
                },
                Err(e) => map_command_error_json(&e, ErrorContext::Default),
            }
        },
    )
    .await
}

/// Applies Rails `invoice_lines_attributes` (supporting `id` edits and `_destroy`)
/// on top of a draft invoice's existing lines, returning the replacement `lines`
/// array for `invoice.update`.
fn merge_nested_invoice_lines(existing_lines: &[Value], incoming: &[Value]) -> Result<Vec<Value>, (StatusCode, Value)> {
    let mut by_id: Vec<(String, Map<String, Value>)> = Vec::with_capacity(existing_lines.len());
    for l in existing_lines {
        let Some(id) = l["id"].as_str() else { continue };
        let mut m = Map::new();
        m.insert("description".into(), l["description"].clone());
        m.insert("quantity".into(), l["quantity"].clone());
        m.insert("unit_price_cents".into(), l["unit_price_cents"].clone());
        m.insert("position".into(), l["position"].clone());
        if !l["service_id"].is_null() {
            m.insert("service_id".into(), l["service_id"].clone());
        }
        if !l["tax_rate_id"].is_null() {
            m.insert("tax_rate_id".into(), l["tax_rate_id"].clone());
        }
        if !l["revenue_account_id"].is_null() {
            m.insert("revenue_account_id".into(), l["revenue_account_id"].clone());
        }
        if !l["segment_id"].is_null() {
            m.insert("segment_id".into(), l["segment_id"].clone());
        }
        if !l["source"].is_null() {
            m.insert("source".into(), l["source"].clone());
        }
        if !l["external_id"].is_null() {
            m.insert("external_id".into(), l["external_id"].clone());
        }
        by_id.push((id.to_owned(), m));
    }

    let mut appended: Vec<Map<String, Value>> = Vec::new();
    let mut destroyed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for item in incoming {
        let Some(obj) = item.as_object() else {
            return Err(validation_error_json("each invoice line must be a JSON object"));
        };
        let destroy = is_truthy_destroy(obj.get("_destroy"));
        if let Some(id_str) = obj.get("id").and_then(Value::as_str) {
            if destroy {
                destroyed_ids.insert(id_str.to_owned());
                continue;
            }
            let Some((_, existing)) = by_id.iter_mut().find(|(eid, _)| eid == id_str) else {
                return Err(api_error_json(
                    StatusCode::NOT_FOUND,
                    "NOT_FOUND",
                    "Invoice line not found",
                    json!({}),
                ));
            };
            let translated = translate_invoice_line_obj(obj)?;
            if let Some(t_obj) = translated.as_object() {
                for (k, v) in t_obj {
                    existing.insert(k.clone(), v.clone());
                }
            }
        } else if !destroy {
            let translated = translate_invoice_line_obj(obj)?;
            if let Value::Object(t_obj) = translated {
                appended.push(t_obj);
            }
        }
    }

    let mut out = Vec::with_capacity(by_id.len() + appended.len());
    for (id, m) in by_id {
        if !destroyed_ids.contains(&id) {
            out.push(Value::Object(m));
        }
    }
    for m in appended {
        out.push(Value::Object(m));
    }
    Ok(out)
}

async fn patch_invoice(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(raw_id): Path<String>,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let raw = match extract_invoice_object(&bytes) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    let mut input = match map_invoice_header_fields(&raw) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    input.insert("id".to_owned(), json!(id));

    match (raw.get("invoice_lines_attributes"), raw.get("lines")) {
        (Some(_), Some(_)) => {
            return validation_error("Provide either invoice_lines_attributes or lines, not both");
        }
        (Some(attr_val), None) => {
            let Some(arr) = attr_val.as_array() else {
                return validation_error("invoice_lines_attributes must be an array");
            };
            let current = match run_cmd(&state, &auth, "invoice.get", json!({ "id": id })).await {
                Ok(v) => v,
                Err(e) => return map_command_error(&e, ErrorContext::Default),
            };
            if current["invoice"]["status"].as_str() != Some("draft") {
                return api_error(
                    StatusCode::CONFLICT,
                    "INVOICE_NOT_DRAFT",
                    "Only draft invoices can be modified",
                    json!({}),
                );
            }
            let existing_lines = current["invoice"]["lines"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            match merge_nested_invoice_lines(existing_lines, arr) {
                Ok(merged) => {
                    input.insert("lines".to_owned(), Value::Array(merged));
                }
                Err((s, v)) => return (s, Json(v)).into_response(),
            }
        }
        (None, Some(lines_val)) => {
            let Some(arr) = lines_val.as_array() else {
                return validation_error("lines must be an array");
            };
            let mut mapped = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return validation_error("each invoice line must be a JSON object");
                };
                match translate_invoice_line_obj(obj) {
                    Ok(l) => mapped.push(l),
                    Err((s, v)) => return (s, Json(v)).into_response(),
                }
            }
            input.insert("lines".to_owned(), Value::Array(mapped));
        }
        (None, None) => {}
    }

    match run_cmd(&state, &auth, "invoice.update", Value::Object(input)).await {
        Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(CommandError::NoChange(_)) => match run_cmd(&state, &auth, "invoice.get", json!({ "id": id })).await {
            Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
                Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
                Err((s, body)) => (s, Json(body)).into_response(),
            },
            Err(e) => map_command_error(&e, ErrorContext::Default),
        },
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn post_invoice_post(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Post).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "books_api.post_invoice", json!({ "id": id })).await {
        Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::PostInvoice),
    }
}

async fn post_invoice_void(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Post).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "books_api.void_invoice", json!({ "id": id })).await {
        Ok(v) => match enrich_invoice_detail_v1(&state, auth.company_id, &v["invoice"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::VoidInvoice),
    }
}

// ── Invoice lines endpoints ───────────────────────────────────────────────────

fn extract_line_payload(bytes: &Bytes) -> Result<Map<String, Value>, (StatusCode, Value)> {
    let body = parse_json_body(bytes)?;
    let Some(mut top) = body.as_object().cloned() else {
        return Err(validation_error_json("Request body must be a JSON object"));
    };
    let Some(line_val) = top.remove("line") else {
        return Err(validation_error_json("Missing required 'line' payload"));
    };
    let Some(obj) = line_val.as_object() else {
        return Err(validation_error_json("'line' must be a JSON object"));
    };
    let translated = translate_invoice_line_obj(obj)?;
    match translated {
        Value::Object(m) => Ok(m),
        _ => unreachable!(),
    }
}

async fn post_invoice_line(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(raw_invoice_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let invoice_id = match parse_uuid_path(&raw_invoice_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let path = format!("/api/v1/books/invoices/{invoice_id}/lines");
    with_idempotency(
        &state,
        auth.company_id,
        &headers,
        &Method::POST,
        &path,
        &bytes,
        || async {
            let mut input = match extract_line_payload(&bytes) {
                Ok(m) => m,
                Err(e) => return e,
            };
            input.insert("invoice_id".to_owned(), json!(invoice_id));
            match run_cmd(&state, &auth, "invoice.add_line", Value::Object(input)).await {
                Ok(v) => (
                    StatusCode::CREATED,
                    json!({ "data": serialize_invoice_line_v1(&v["line"]) }),
                ),
                Err(e) => map_command_error_json(&e, ErrorContext::Default),
            }
        },
    )
    .await
}

async fn patch_invoice_line(
    State(state): State<AppState>,
    auth: V1Auth,
    Path((raw_invoice_id, raw_line_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let invoice_id = match parse_uuid_path(&raw_invoice_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let line_id = match parse_uuid_path(&raw_line_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut input = match extract_line_payload(&bytes) {
        Ok(m) => m,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    input.insert("invoice_id".to_owned(), json!(invoice_id));
    input.insert("line_id".to_owned(), json!(line_id));

    match run_cmd(&state, &auth, "invoice.update_line", Value::Object(input)).await {
        Ok(v) => (
            StatusCode::OK,
            Json(json!({ "data": serialize_invoice_line_v1(&v["line"]) })),
        )
            .into_response(),
        Err(CommandError::NoChange(_)) => {
            match run_cmd(&state, &auth, "invoice.get", json!({ "id": invoice_id })).await {
                Ok(v) => {
                    let found = v["invoice"]["lines"]
                        .as_array()
                        .and_then(|arr| arr.iter().find(|l| l["id"].as_str() == Some(&line_id.to_string())));
                    match found {
                        Some(l) => {
                            (StatusCode::OK, Json(json!({ "data": serialize_invoice_line_v1(l) }))).into_response()
                        }
                        None => api_error(StatusCode::NOT_FOUND, "NOT_FOUND", "Record not found", json!({})),
                    }
                }
                Err(e) => map_command_error(&e, ErrorContext::Default),
            }
        }
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn delete_invoice_line(
    State(state): State<AppState>,
    auth: V1Auth,
    Path((raw_invoice_id, raw_line_id)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Prepare).await {
        return resp;
    }
    let invoice_id = match parse_uuid_path(&raw_invoice_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let line_id = match parse_uuid_path(&raw_line_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(
        &state,
        &auth,
        "invoice.delete_line",
        json!({ "invoice_id": invoice_id, "line_id": line_id }),
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

// ── Payments endpoints ────────────────────────────────────────────────────────

async fn get_payments(
    State(state): State<AppState>,
    auth: V1Auth,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut input = match parse_page_query(&params) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(raw_cid) = params.get("contact_id").filter(|s| !s.is_empty()) {
        let cid = match Uuid::parse_str(raw_cid) {
            Ok(id) => id,
            Err(_) => return validation_error("contact_id must be a valid UUID"),
        };
        input.insert("contact_id".to_owned(), json!(cid));
    }
    if let Some(status) = params.get("status").filter(|s| !s.is_empty()) {
        input.insert("status".to_owned(), json!(status));
    }
    if let Some(from) = params.get("from").filter(|s| !s.is_empty()) {
        input.insert("from".to_owned(), json!(from));
    }
    if let Some(to) = params.get("to").filter(|s| !s.is_empty()) {
        input.insert("to".to_owned(), json!(to));
    }
    if let Some(q) = params.get("q").filter(|s| !s.is_empty()) {
        input.insert("q".to_owned(), json!(q));
    }
    run_read(&state, &auth, "payment.list_page", Value::Object(input)).await
}

async fn get_payment(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "payment.get", json!({ "id": id })).await {
        Ok(v) => match enrich_payment_detail_v1(&state, auth.company_id, &v["payment"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn get_payment_by_external_id(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(external_id): Path<String>,
) -> Response {
    if let Err(resp) = auth.require_read() {
        return resp;
    }
    match run_cmd(
        &state,
        &auth,
        "payment.get_by_external_id",
        json!({ "external_id": external_id }),
    )
    .await
    {
        Ok(v) => (StatusCode::OK, Json(json!({ "data": v["payment"] }))).into_response(),
        Err(e) => map_command_error(&e, ErrorContext::Default),
    }
}

async fn post_payment(State(state): State<AppState>, auth: V1Auth, headers: HeaderMap, bytes: Bytes) -> Response {
    // Peek at whether `gross_amount_cents` is provided so we enforce the right
    // scope (`Post` for split immediate GL posting, `Prepare` for plain record).
    let is_split = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("payment").and_then(|p| p.get("gross_amount_cents")).cloned())
        .is_some_and(|g| !g.is_null());
    let required_scope = if is_split {
        Permission::Post
    } else {
        Permission::Prepare
    };
    if let Err(resp) = auth.require_write(&state, required_scope).await {
        return resp;
    }

    with_idempotency(
        &state,
        auth.company_id,
        &headers,
        &Method::POST,
        "/api/v1/books/payments",
        &bytes,
        || async {
            let body = match parse_json_body(&bytes) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let Some(mut top) = body.as_object().cloned() else {
                return validation_error_json("Request body must be a JSON object");
            };
            let Some(pay_val) = top.remove("payment") else {
                return validation_error_json("Missing required 'payment' payload");
            };
            let Some(raw) = pay_val.as_object() else {
                return validation_error_json("'payment' must be a JSON object");
            };

            let has_gross = raw.get("gross_amount_cents").is_some_and(|v| !v.is_null());

            if has_gross {
                const SPLIT_ALLOWED: &[&str] = &[
                    "contact_id",
                    "payment_reference",
                    "method",
                    "received_at",
                    "currency",
                    "amount_cents",
                    "gross_amount_cents",
                    "fee_cents",
                    "fee_account_id",
                    "fee_description",
                    "status",
                    "notes",
                    "external_source",
                    "external_id",
                    "applications",
                ];
                let mut input = Map::new();
                for (k, v) in raw {
                    if SPLIT_ALLOWED.contains(&k.as_str()) {
                        input.insert(k.clone(), v.clone());
                    }
                }
                match run_cmd(&state, &auth, "payment.record_with_split", Value::Object(input)).await {
                    Ok(v) => match enrich_payment_detail_v1(&state, auth.company_id, &v["payment"]).await {
                        Ok(data) => (StatusCode::CREATED, json!({ "data": data })),
                        Err(e) => e,
                    },
                    Err(e) => map_command_error_json(&e, ErrorContext::Default),
                }
            } else {
                const PLAIN_ALLOWED: &[&str] = &[
                    "contact_id",
                    "payment_reference",
                    "method",
                    "received_at",
                    "currency",
                    "amount_cents",
                    "status",
                    "notes",
                    "external_source",
                    "external_id",
                ];
                let mut input = Map::new();
                for (k, v) in raw {
                    if PLAIN_ALLOWED.contains(&k.as_str()) {
                        input.insert(k.clone(), v.clone());
                    }
                }
                // Public v1 API payments post through clearing when applied
                // (matching Rails `PaymentsController#apply` `post_gl: true`).
                input.insert("receipt_mode".to_owned(), json!("clearing"));

                match run_cmd(&state, &auth, "payment.record", Value::Object(input)).await {
                    Ok(v) => match enrich_payment_detail_v1(&state, auth.company_id, &v["payment"]).await {
                        Ok(data) => (StatusCode::CREATED, json!({ "data": data })),
                        Err(e) => e,
                    },
                    Err(e) => map_command_error_json(&e, ErrorContext::Default),
                }
            }
        },
    )
    .await
}

async fn post_payment_apply(
    State(state): State<AppState>,
    auth: V1Auth,
    Path(raw_id): Path<String>,
    bytes: Bytes,
) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Post).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let body = match parse_json_body(&bytes) {
        Ok(v) => v,
        Err((s, v)) => return (s, Json(v)).into_response(),
    };
    let Some(mut top) = body.as_object().cloned() else {
        return validation_error("Request body must be a JSON object");
    };
    let applications = top.remove("applications").unwrap_or_else(|| json!([]));
    let input = json!({
        "payment_id": id,
        "applications": applications,
    });
    match run_cmd(&state, &auth, "payment.apply", input).await {
        Ok(v) => match enrich_payment_detail_v1(&state, auth.company_id, &v["payment"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::ApplyPayment),
    }
}

async fn post_payment_void(State(state): State<AppState>, auth: V1Auth, Path(raw_id): Path<String>) -> Response {
    if let Err(resp) = auth.require_write(&state, Permission::Post).await {
        return resp;
    }
    let id = match parse_uuid_path(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match run_cmd(&state, &auth, "books_api.void_payment", json!({ "id": id })).await {
        Ok(v) => match enrich_payment_detail_v1(&state, auth.company_id, &v["payment"]).await {
            Ok(data) => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
            Err((s, body)) => (s, Json(body)).into_response(),
        },
        Err(e) => map_command_error(&e, ErrorContext::VoidPayment),
    }
}

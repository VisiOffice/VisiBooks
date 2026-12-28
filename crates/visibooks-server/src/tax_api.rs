//! Versioned read-only HTTP API for the tax product (`/api/v1/books/tax/...`, Issue #124).
//!
//! Decouples the tax product's integration contract from the evolving MCP/agent
//! surface. Every endpoint is strictly read-only, authenticates an API key
//! holding the `read` scope, enforces multi-company entity grants, dispatches
//! exclusively through existing registered read commands (`company.get`,
//! `report.trial_balance`, `report.profit_loss`, `report.snapshot`,
//! `bank_transaction.list`, `report.account_activity`, `ledger.lineage`), and
//! never queries the ledger directly in the HTTP layer.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::{FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{self, AgentKeyAuthError, Permission, check_agent_key_active};
use visibooks_store::access::{self, AgentKey, NewAgentKey};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{Store, settings};

use crate::commands::{self, CommandError, Mode};
use crate::{Actor, AppState, auth};

/// Version identifier of the tax read API contract.
pub const TAX_READ_API_VERSION: &str = "v1";

/// OAuth scope string granted to read-only tax product connectors (`SEAM(#34)`).
pub const OAUTH_READ_ONLY_SCOPE: &str = "books.read";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/books/tax/entities", get(get_entities))
        .route("/api/v1/books/tax/trial_balance", get(get_trial_balance))
        .route("/api/v1/books/tax/profit_loss", get(get_profit_loss))
        .route("/api/v1/books/tax/snapshot", get(get_snapshot))
        .route("/api/v1/books/tax/account_activity", get(get_account_activity))
        .route("/api/v1/books/tax/lineage", get(get_lineage))
}

// ── SEAM(#34): OAuth `books.read` key minting ─────────────────────────────────

/// Result returned when Connector OAuth (#34) mints a read-only multi-company
/// API key for the `books.read` scope.
#[derive(Debug, Clone)]
pub struct MintedReadOnlyKey {
    pub key: AgentKey,
    pub raw_key: String,
    pub granted_company_ids: Vec<Uuid>,
    pub scope: &'static str,
}

/// SEAM(#34): OAuth `books.read` consent key minting entry point.
///
/// When Connector OAuth (#34) exchanges an authorization code approved with
/// scope `books.read` (and NOT the broader read/write `books` scope) for a set
/// of owner-selected companies, `/oauth/token` should call this function to
/// mint a read-only API key holding ONLY `[Permission::Read]` (`read_only =
/// true`) with explicit `agent_key_entity_grants` rows for every chosen
/// company.
///
/// Expected signature for #34:
/// ```ignore
/// pub async fn mint_oauth_read_only_key(
///     store: &Store,
///     owner_person_id: Uuid,
///     client_name: &str,
///     company_ids: &[Uuid],
///     expires_at: Option<DateTime<Utc>>,
///     now: DateTime<Utc>,
/// ) -> Result<MintedReadOnlyKey, CommandError>
/// ```
pub async fn mint_oauth_read_only_key(
    store: &Store,
    owner_person_id: Uuid,
    client_name: &str,
    company_ids: &[Uuid],
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<MintedReadOnlyKey, CommandError> {
    let trimmed_client = client_name.trim();
    if trimmed_client.is_empty() || trimmed_client.chars().count() > 110 {
        return Err(CommandError::Invalid("client_name must be 1-110 characters".into()));
    }
    if let Some(exp) = expires_at
        && exp <= now
    {
        return Err(CommandError::Invalid("expires_at must be in the future".into()));
    }

    // Deduplicate and order deterministically.
    let unique_ids: Vec<Uuid> = company_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let Some(&primary_company_id) = unique_ids.first() else {
        return Err(CommandError::Invalid("at least one company_id must be granted".into()));
    };

    let key_name = format!("{trimmed_client} (OAuth)");
    let (raw_key, key_hash) = auth::new_agent_key();
    let scopes = [Permission::Read];

    let mut tx = store.begin_unscoped().await?;
    for &cid in &unique_ids {
        // Verify the consenting person has access to every selected company
        // without disclosing whether unknown companies exist.
        if access::role_of(&mut tx, cid, owner_person_id).await?.is_none() {
            tx.rollback().await.ok();
            return Err(CommandError::NotFound("company"));
        }
    }

    let key = access::create_multi_company_agent_key(
        &mut tx,
        NewAgentKey {
            company_id: primary_company_id,
            name: &key_name,
            key_hash: &key_hash,
            scopes: &scopes,
            read_only: true,
            expires_at,
            created_by: owner_person_id,
            now,
        },
        &unique_ids,
    )
    .await?;

    // Record the grant in each granted company's audit log (never logging the
    // raw secret or its hash).
    for &cid in &unique_ids {
        sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
            .bind(cid.to_string())
            .execute(&mut *tx)
            .await?;
        events::append(
            &mut tx,
            NewEvent {
                company_id: cid,
                kind: "agent_key.created",
                entity_id: Some(key.id),
                actor_kind: ActorKind::Person,
                actor_id: Some(owner_person_id),
                command: None,
                mutation_decision_id: None,
                payload: &json!({
                    "name": key.name,
                    "scopes": ["read"],
                    "read_only": true,
                    "oauth_scope": OAUTH_READ_ONLY_SCOPE,
                    "expires_at": key.expires_at,
                    "granted_company_count": unique_ids.len(),
                }),
                at: now,
            },
        )
        .await?;
    }

    tx.commit().await?;

    Ok(MintedReadOnlyKey {
        key,
        raw_key,
        granted_company_ids: unique_ids,
        scope: OAUTH_READ_ONLY_SCOPE,
    })
}

// ── Error envelopes ───────────────────────────────────────────────────────────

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

fn bad_request(code: &str, message: impl Into<String>) -> Response {
    api_error(StatusCode::BAD_REQUEST, code, message, json!({}))
}

fn map_command_error(err: &CommandError) -> Response {
    if let CommandError::Internal(inner) = err {
        tracing::error!(error = ?inner, "tax read API command failed");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Internal server error",
            json!({}),
        );
    }

    match err.code() {
        "agents_paused" | "AGENTS_PAUSED" => {
            return api_error(
                StatusCode::LOCKED,
                "AGENTS_PAUSED",
                "Agent access is paused for this entity",
                json!({}),
            );
        }
        "read_only_key" => {
            return api_error(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                "API key is read-only",
                json!({}),
            );
        }
        "invalid_lineage_subject" => {
            return bad_request("INVALID_LINEAGE_SUBJECT", err.to_string());
        }
        _ => {}
    }

    match err {
        CommandError::NotFound("account") => api_error(
            StatusCode::NOT_FOUND,
            "ACCOUNT_NOT_FOUND",
            "No account matching account_id/account_number",
            json!({}),
        ),
        CommandError::NotFound(_) => api_error(StatusCode::NOT_FOUND, "NOT_FOUND", "Record not found", json!({})),
        CommandError::Invalid(msg) => bad_request("VALIDATION_ERROR", msg.clone()),
        CommandError::Refused { detail, .. } | CommandError::RefusedWith { detail, .. } => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            detail.clone(),
            json!({}),
        ),
        CommandError::Forbidden(msg) | CommandError::NotEntitled(msg) => {
            api_error(StatusCode::FORBIDDEN, "FORBIDDEN", msg.clone(), json!({}))
        }
        CommandError::PersonOnly(_) => api_error(StatusCode::FORBIDDEN, "FORBIDDEN", err.to_string(), json!({})),
        CommandError::EntitlementUnavailable | CommandError::OrganisationsUnavailable => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "Service temporarily unavailable",
            json!({}),
        ),
        other => api_error(StatusCode::CONFLICT, "CONFLICT", other.to_string(), json!({})),
    }
}

// ── Authentication & multi-company entity resolution ──────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntityAccessKind {
    Grant,
    Bound,
}

impl EntityAccessKind {
    const fn as_str(self) -> &'static str {
        match self {
            EntityAccessKind::Grant => "grant",
            EntityAccessKind::Bound => "bound",
        }
    }
}

struct TaxApiAuth {
    key_id: Uuid,
    scopes: Vec<Permission>,
    read_only: bool,
    entities: Vec<(Uuid, EntityAccessKind)>,
}

impl TaxApiAuth {
    fn actor_for(&self, company_id: Uuid) -> Actor {
        Actor::Agent {
            key_id: self.key_id,
            company_id,
            scopes: self.scopes.clone(),
            read_only: self.read_only,
        }
    }

    fn has_entity(&self, company_id: Uuid) -> bool {
        self.entities.iter().any(|(id, _)| *id == company_id)
    }

    fn resolve_entity(&self, headers: &HeaderMap, query_entity_id: Option<&str>) -> Result<Uuid, Response> {
        let header_val = headers
            .get("x-books-entity-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let query_val = query_entity_id.map(str::trim).filter(|s| !s.is_empty());

        let requested = match (header_val, query_val) {
            (Some(h), Some(q)) if h != q => {
                return Err(bad_request(
                    "VALIDATION_ERROR",
                    "X-Books-Entity-Id header and entity_id query parameter must match",
                ));
            }
            (Some(h), _) => Some(h),
            (None, Some(q)) => Some(q),
            (None, None) => None,
        };

        if let Some(raw_id) = requested {
            let Ok(company_id) = Uuid::parse_str(raw_id) else {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "ENTITY_NOT_GRANTED",
                    "API key has no access to this entity",
                    json!({}),
                ));
            };
            if !self.has_entity(company_id) {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "ENTITY_NOT_GRANTED",
                    "API key has no access to this entity",
                    json!({}),
                ));
            }
            return Ok(company_id);
        }

        match self.entities.as_slice() {
            [(only, _)] => Ok(*only),
            [] => Err(api_error(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "API key has no granted entities",
                json!({}),
            )),
            _ => Err(api_error(
                StatusCode::FORBIDDEN,
                "ENTITY_REQUIRED",
                "This key has access to multiple entities — pass entity_id or X-Books-Entity-Id",
                json!({}),
            )),
        }
    }
}

impl FromRequestParts<AppState> for TaxApiAuth {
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

        if !permissions::scopes_allow(&key.scopes, Permission::Read) {
            tx.rollback().await.ok();
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "SCOPE_MISSING",
                "API key missing required scope: read",
                json!({}),
            ));
        }

        let granted_ids = access::list_agent_key_granted_company_ids(&mut tx, key.id)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e)))?;

        access::touch_agent_key_last_used(&mut tx, key.id, now)
            .await
            .map_err(|e| map_command_error(&CommandError::Internal(e)))?;
        tx.commit()
            .await
            .map_err(|e| map_command_error(&CommandError::from(e)))?;

        let entities = if granted_ids.is_empty() {
            vec![(key.company_id, EntityAccessKind::Bound)]
        } else {
            // A grant only stands while the person who consented still has a
            // role in that company (same resolver as command dispatch), so a
            // key does not keep reading a company its owner has left.
            let mut still_granted = Vec::with_capacity(granted_ids.len());
            for id in granted_ids {
                let role =
                    crate::commands::access_control::resolve_person_role_for_dispatch(state, id, key.created_by, now)
                        .await
                        .map_err(|e| map_command_error(&e))?;
                if role.is_some() {
                    still_granted.push((id, EntityAccessKind::Grant));
                }
            }
            still_granted
        };

        Ok(TaxApiAuth {
            key_id: key.id,
            scopes: key.scopes,
            read_only: key.read_only,
            entities,
        })
    }
}

/// Ensures books have been opened (`ledger_start_date` present) and agent
/// access is not paused for `company_id`, matching the `/api/v1/books/...`
/// preconditions (`412 BOOKS_NOT_SETUP`, `423 AGENTS_PAUSED`).
async fn ensure_books_ready(state: &AppState, company_id: Uuid) -> Result<(), Response> {
    let mut tx = state
        .store
        .begin(company_id)
        .await
        .map_err(|e| map_command_error(&CommandError::Internal(e)))?;
    let cs = settings::get(&mut tx, company_id)
        .await
        .map_err(|e| map_command_error(&CommandError::Internal(e)))?;
    tx.rollback().await.ok();

    let Some(cs) = cs.filter(|s| s.ledger_start_date.is_some()) else {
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
    Ok(())
}

async fn run_read_cmd(
    state: &AppState,
    auth: &TaxApiAuth,
    company_id: Uuid,
    command: &str,
    input: Value,
) -> Result<Value, Response> {
    let actor = auth.actor_for(company_id);
    commands::run(
        state,
        &actor,
        company_id,
        command,
        input,
        Mode::Commit { confirm_token: None },
    )
    .await
    .map_err(|e| map_command_error(&e))
}

// ── Shared query parameter parsers ────────────────────────────────────────────

fn non_empty<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    params.get(key).map(|s| s.trim()).filter(|s| !s.is_empty())
}

fn parse_optional_date(params: &HashMap<String, String>, key: &str) -> Result<Option<NaiveDate>, Response> {
    let Some(raw) = non_empty(params, key) else {
        return Ok(None);
    };
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").map(Some).map_err(|_| {
        bad_request(
            "VALIDATION_ERROR",
            format!("{key} must be a valid ISO date (YYYY-MM-DD)"),
        )
    })
}

fn parse_optional_basis(params: &HashMap<String, String>) -> Result<Option<&'static str>, Response> {
    let Some(raw) = non_empty(params, "basis") else {
        return Ok(None);
    };
    if raw.eq_ignore_ascii_case("accrual") {
        Ok(Some("accrual"))
    } else if raw.eq_ignore_ascii_case("cash") {
        Ok(Some("cash"))
    } else {
        Err(bad_request("VALIDATION_ERROR", "basis must be accrual or cash"))
    }
}

// ── 1. GET /api/v1/books/tax/entities ─────────────────────────────────────────

async fn get_entities(State(state): State<AppState>, auth: TaxApiAuth) -> Response {
    let mut entities = Vec::with_capacity(auth.entities.len());
    for &(company_id, access_kind) in &auth.entities {
        let res = match run_read_cmd(&state, &auth, company_id, "company.get", json!({})).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let company = &res["company"];
        entities.push(json!({
            "entity_id": company["id"],
            "name": company["name"],
            "access": access_kind.as_str(),
            "base_currency": company["base_currency"],
            "fiscal_year_start_month": company["fiscal_year_start_month"],
        }));
    }
    (
        StatusCode::OK,
        Json(json!({
            "api_version": TAX_READ_API_VERSION,
            "entities": entities,
        })),
    )
        .into_response()
}

// ── 2. GET /api/v1/books/tax/trial_balance ────────────────────────────────────

async fn get_trial_balance(
    State(state): State<AppState>,
    auth: TaxApiAuth,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match auth.resolve_entity(&headers, non_empty(&params, "entity_id")) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_books_ready(&state, company_id).await {
        return resp;
    }

    let as_of = match parse_optional_date(&params, "as_of") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let basis = match parse_optional_basis(&params) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let mut input = Map::new();
    if let Some(d) = as_of {
        input.insert("as_of".into(), json!(d));
    }
    if let Some(b) = basis {
        input.insert("basis".into(), json!(b));
    }

    let report = match run_read_cmd(&state, &auth, company_id, "report.trial_balance", Value::Object(input)).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let lines: Vec<Value> = report["accounts"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|line| {
                    json!({
                        "account_id": line["account_id"],
                        "account_code": line["account_number"],
                        "account_name": line["account_name"],
                        "account_type": line["account_type"],
                        "debit_minor": line["debit_total"],
                        "credit_minor": line["credit_total"],
                        "balance_minor": line["balance"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    (
        StatusCode::OK,
        Json(json!({
            "basis": report["basis"],
            "as_of": report["as_of"],
            "ledger_fingerprint": report["ledger_fingerprint"],
            "lines": lines,
        })),
    )
        .into_response()
}

// ── 3. GET /api/v1/books/tax/profit_loss ──────────────────────────────────────

async fn get_profit_loss(
    State(state): State<AppState>,
    auth: TaxApiAuth,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match auth.resolve_entity(&headers, non_empty(&params, "entity_id")) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_books_ready(&state, company_id).await {
        return resp;
    }

    let from = match parse_optional_date(&params, "from") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let to = match parse_optional_date(&params, "to") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    if let (Some(f), Some(t)) = (from, to)
        && f > t
    {
        return bad_request("VALIDATION_ERROR", "from must be on or before to");
    }
    let basis = match parse_optional_basis(&params) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let mut input = Map::new();
    if let Some(d) = from {
        input.insert("from".into(), json!(d));
    }
    if let Some(d) = to {
        input.insert("to".into(), json!(d));
    }
    if let Some(b) = basis {
        input.insert("basis".into(), json!(b));
    }

    let report = match run_read_cmd(&state, &auth, company_id, "report.profit_loss", Value::Object(input)).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut accounts = Vec::new();
    for section in ["revenue", "expenses"] {
        if let Some(arr) = report[section].as_array() {
            for line in arr {
                accounts.push(json!({
                    "account_id": line["account_id"],
                    "account_code": line["account_number"],
                    "account_name": line["account_name"],
                    "account_type": line["account_type"],
                    "amount_minor": line["balance"],
                }));
            }
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "basis": report["basis"],
            "period": {
                "from": report["from"],
                "to": report["to"],
            },
            "totals": {
                "revenue_minor": report["revenue_total"],
                "expenses_minor": report["expense_total"],
                "net_income_minor": report["net_income"],
            },
            "accounts": accounts,
        })),
    )
        .into_response()
}

// ── 4. GET /api/v1/books/tax/snapshot ─────────────────────────────────────────

async fn get_snapshot(
    State(state): State<AppState>,
    auth: TaxApiAuth,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match auth.resolve_entity(&headers, non_empty(&params, "entity_id")) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_books_ready(&state, company_id).await {
        return resp;
    }

    let as_of = match parse_optional_date(&params, "as_of") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let from = match parse_optional_date(&params, "from") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    if let (Some(f), Some(a)) = (from, as_of)
        && f > a
    {
        return bad_request("VALIDATION_ERROR", "from must be on or before as_of");
    }
    let basis = match parse_optional_basis(&params) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let mut input = Map::new();
    if let Some(d) = as_of {
        input.insert("as_of".into(), json!(d));
    }
    if let Some(d) = from {
        input.insert("from".into(), json!(d));
    }
    if let Some(b) = basis {
        input.insert("basis".into(), json!(b));
    }

    let snap = match run_read_cmd(&state, &auth, company_id, "report.snapshot", Value::Object(input)).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Populate pending bank transaction workload through the registered read
    // command (`bank_transaction.list`) rather than querying the ledger in HTTP.
    let mut pending_total: usize = 0;
    let mut pending_by_feed: BTreeMap<String, usize> = BTreeMap::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut list_input = json!({ "status": "pending", "limit": 500 });
        if let Some(ref c) = cursor {
            list_input["cursor"] = json!(c);
        }
        let page = match run_read_cmd(&state, &auth, company_id, "bank_transaction.list", list_input).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Some(txns) = page["transactions"].as_array() {
            for t in txns {
                pending_total += 1;
                if let Some(feed_id) = t["feed_account_id"].as_str() {
                    *pending_by_feed.entry(feed_id.to_owned()).or_insert(0) += 1;
                }
            }
        }
        let Some(next) = page["next_cursor"].as_str().map(str::to_owned) else {
            break;
        };
        cursor = Some(next);
    }

    (
        StatusCode::OK,
        Json(json!({
            "as_of": snap["as_of"],
            "period": snap["period"],
            "basis": snap["basis"],
            "balance_sheet": {
                "assets_minor": snap["balance_sheet"]["assets"],
                "liabilities_minor": snap["balance_sheet"]["liabilities"],
                "equity_minor": snap["balance_sheet"]["equity"],
                "current_earnings_minor": snap["balance_sheet"]["current_earnings"],
                "in_balance": snap["balance_sheet"]["in_balance"],
            },
            "profit_loss": {
                "revenue_minor": snap["profit_loss"]["revenue"],
                "expenses_minor": snap["profit_loss"]["expenses"],
                "net_income_minor": snap["profit_loss"]["net_income"],
            },
            "workload": {
                "pending_transactions": pending_total,
                "pending_by_feed": pending_by_feed,
                "draft_entries": snap["workload"]["draft_entries"],
            },
        })),
    )
        .into_response()
}

// ── 5. GET /api/v1/books/tax/account_activity ─────────────────────────────────

async fn get_account_activity(
    State(state): State<AppState>,
    auth: TaxApiAuth,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match auth.resolve_entity(&headers, non_empty(&params, "entity_id")) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_books_ready(&state, company_id).await {
        return resp;
    }

    let account_id_raw = non_empty(&params, "account_id");
    let account_number_raw = non_empty(&params, "account_number");
    let mut input = Map::new();

    match (account_id_raw, account_number_raw) {
        (Some(_), Some(_)) => {
            return bad_request(
                "VALIDATION_ERROR",
                "provide at most one of account_id or account_number",
            );
        }
        (None, None) => {
            return bad_request("VALIDATION_ERROR", "provide either account_id or account_number");
        }
        (Some(raw_id), None) => {
            let Ok(id) = Uuid::parse_str(raw_id) else {
                return bad_request("VALIDATION_ERROR", "account_id must be a valid UUID");
            };
            input.insert("account_id".into(), json!(id));
        }
        (None, Some(num)) => {
            input.insert("account_number".into(), json!(num));
        }
    }

    let from = match parse_optional_date(&params, "from") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let to = match parse_optional_date(&params, "to") {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    if let (Some(f), Some(t)) = (from, to)
        && f > t
    {
        return bad_request("VALIDATION_ERROR", "from must be on or before to");
    }
    let basis = match parse_optional_basis(&params) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    if let Some(d) = from {
        input.insert("from".into(), json!(d));
    }
    if let Some(d) = to {
        input.insert("to".into(), json!(d));
    }
    if let Some(b) = basis {
        input.insert("basis".into(), json!(b));
    }
    if let Some(raw_limit) = non_empty(&params, "limit") {
        let Ok(n) = raw_limit.parse::<i64>() else {
            return bad_request("VALIDATION_ERROR", "limit must be an integer");
        };
        input.insert("limit".into(), json!(n));
    }
    if let Some(cursor) = non_empty(&params, "cursor") {
        input.insert("cursor".into(), json!(cursor));
    }

    let report = match run_read_cmd(
        &state,
        &auth,
        company_id,
        "report.account_activity",
        Value::Object(input),
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let lines: Vec<Value> = report["lines"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|line| {
                    json!({
                        "date": line["entry_date"],
                        "entry_id": line["journal_entry_id"],
                        "line_id": line["id"],
                        "memo": line["memo"].as_str().unwrap_or(""),
                        "debit_minor": line["debit"],
                        "credit_minor": line["credit"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    (
        StatusCode::OK,
        Json(json!({
            "account": {
                "id": report["account"]["id"],
                "number": report["account"]["number"],
                "name": report["account"]["name"],
                "type": report["account"]["account_type"],
                "normal_balance": report["account"]["normal_balance"],
            },
            "basis": report["basis"],
            "from": report["from"],
            "to": report["to"],
            "line_count": report["line_count"],
            "net_change_minor": report["net_change"],
            "range_net_change_minor": report["range_net_change"],
            "truncated": report["truncated"],
            "next_cursor": report["next_cursor"],
            "lines": lines,
        })),
    )
        .into_response()
}

// ── 6. GET /api/v1/books/tax/lineage ──────────────────────────────────────────

async fn get_lineage(
    State(state): State<AppState>,
    auth: TaxApiAuth,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match auth.resolve_entity(&headers, non_empty(&params, "entity_id")) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_books_ready(&state, company_id).await {
        return resp;
    }

    let record_type = non_empty(&params, "record_type");
    let record_id = non_empty(&params, "record_id");
    let je_id = non_empty(&params, "journal_entry_id");
    let jl_id = non_empty(&params, "journal_line_id");
    let bt_id = non_empty(&params, "bank_transaction_id");

    let has_typed = record_type.is_some() || record_id.is_some();
    let explicit_count = [je_id, jl_id, bt_id].into_iter().filter(Option::is_some).count();

    let (field_name, raw_uuid) = if has_typed {
        if explicit_count > 0 {
            return bad_request(
                "INVALID_LINEAGE_SUBJECT",
                "Provide either (record_type, record_id) or one of journal_entry_id, journal_line_id, bank_transaction_id",
            );
        }
        let (Some(rt), Some(rid)) = (record_type, record_id) else {
            return bad_request(
                "INVALID_LINEAGE_SUBJECT",
                "Both record_type and record_id are required together",
            );
        };
        let field = match rt {
            "journal_entry" => "journal_entry_id",
            "journal_line" => "journal_line_id",
            "bank_transaction" => "bank_transaction_id",
            _ => {
                return bad_request(
                    "INVALID_LINEAGE_SUBJECT",
                    "record_type must be journal_entry, journal_line, or bank_transaction",
                );
            }
        };
        (field, rid)
    } else if explicit_count == 1 {
        if let Some(id) = je_id {
            ("journal_entry_id", id)
        } else if let Some(id) = jl_id {
            ("journal_line_id", id)
        } else {
            ("bank_transaction_id", bt_id.expect("checked above"))
        }
    } else {
        return bad_request(
            "INVALID_LINEAGE_SUBJECT",
            "Provide exactly one lineage subject (record_type + record_id, or one of journal_entry_id, journal_line_id, bank_transaction_id)",
        );
    };

    let Ok(parsed_id) = Uuid::parse_str(raw_uuid) else {
        return bad_request("INVALID_LINEAGE_SUBJECT", format!("{field_name} must be a valid UUID"));
    };

    let mut input = Map::new();
    input.insert(field_name.to_owned(), json!(parsed_id));

    let lineage = match run_read_cmd(&state, &auth, company_id, "ledger.lineage", Value::Object(input)).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    (StatusCode::OK, Json(json!({ "lineage": lineage }))).into_response()
}

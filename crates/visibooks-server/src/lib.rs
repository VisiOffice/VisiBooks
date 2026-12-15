//! The VisiBooks server: REST, MCP and background workers over one command
//! registry. See `commands/mod.rs` for how a command runs.

pub mod auth;
pub mod commands;
pub mod confirm;
pub mod mcp;

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_store::Store;

use crate::commands::{CommandError, Mode};

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    /// Read through `Cx::now` in commands; tests swap it to move time.
    pub clock: Clock,
    pub confirm: confirm::ConfirmKey,
    /// Accept `X-Dev-Person` as sign-in. Never on in production; replaced by
    /// suite sign-in (webauth-rs).
    pub dev_auth: bool,
}

impl AppState {
    pub fn new(store: Store, confirm: confirm::ConfirmKey) -> Self {
        Self {
            store,
            clock: Arc::new(Utc::now),
            confirm,
            dev_auth: false,
        }
    }
}

/// Who is acting.
#[derive(Debug, Clone)]
pub enum Actor {
    Person {
        person_id: Uuid,
    },
    Agent {
        key_id: Uuid,
        company_id: Uuid,
        scopes: Vec<Permission>,
    },
    /// Background workers. Never reachable from a request.
    System,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/commands", get(list_commands))
        .route("/api/companies/{company_id}/commands/{name}", post(run_command))
        .route("/mcp", post(mcp::handle))
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Response {
    match state.store.ping().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false }))).into_response(),
    }
}

async fn list_commands() -> Json<Value> {
    Json(json!({ "commands": visibooks_domain::commands::all().collect::<Vec<_>>() }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRequest {
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub preview: bool,
    pub confirm_token: Option<String>,
}

async fn run_command(
    State(state): State<AppState>,
    actor: auth::Authenticated,
    Path((company_id, name)): Path<(Uuid, String)>,
    Json(req): Json<CommandRequest>,
) -> Response {
    let input = if req.input.is_null() { json!({}) } else { req.input };
    let mode = if req.preview {
        Mode::Preview
    } else {
        Mode::Commit {
            confirm_token: req.confirm_token,
        }
    };
    match commands::run(&state, &actor.0, company_id, &name, input, mode).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(&e),
    }
}

pub fn error_response(e: &CommandError) -> Response {
    if let CommandError::Internal(err) = e {
        tracing::error!(error = ?err, "command failed");
    }
    let message = match e {
        CommandError::Internal(_) => "internal error".to_owned(),
        other => other.to_string(),
    };
    (
        e.status(),
        Json(json!({ "error": { "code": e.code(), "message": message } })),
    )
        .into_response()
}

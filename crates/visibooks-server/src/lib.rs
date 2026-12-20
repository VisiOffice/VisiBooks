//! The VisiBooks server: REST, MCP and background workers over one command
//! registry. See `commands/mod.rs` for how a command runs.

pub mod auth;
pub mod commands;
pub mod confirm;
pub mod credentials;
pub mod entitlement;
pub mod invariants;
pub mod mailer;
pub mod mcp;
pub mod provider;
pub mod storage;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::attachment::sanitize_content_disposition_filename;
use visibooks_domain::permissions::{Permission, Role, RolePermissions, permissions_for_role};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{Store, access};

use crate::commands::{CommandError, Mode};

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    /// Read through `Cx::now` in commands; tests swap it to move time.
    pub clock: Clock,
    pub confirm: confirm::ConfirmKey,
    /// Accept `X-Dev-Person` as sign-in. Never on in production; only enabled
    /// explicitly via `--dev-auth`.
    pub dev_auth: bool,
    /// Suite OIDC browser sign-in (`webauth`). `None` when browser sign-in is
    /// not configured.
    pub webauth: Option<webauth::Auth>,
    /// Product/feature entitlement provider. Defaults to [`entitlement::AlwaysEntitled`].
    pub entitlement: Arc<dyn entitlement::Entitlement>,
    /// Domain used to build receipt inbox email addresses (`receipts+<token>@<domain>`).
    pub inbox_domain: String,
    /// Object storage for attachments and other binary blobs.
    pub blobs: Arc<dyn storage::BlobStore>,
    /// AEAD cipher for bank connection credentials at rest.
    pub credential_cipher: credentials::CredentialCipher,
    /// Registry of bank/card provider adapters.
    pub providers: Arc<provider::ProviderRegistry>,
    /// Outbound email transport (defaults to [`mailer::RecordingMailer`]).
    pub mailer: Arc<dyn mailer::Mailer>,
}

impl AppState {
    pub fn new(store: Store, confirm: confirm::ConfirmKey) -> Self {
        let download_key =
            storage::DownloadSigningKey::from_subkey(confirm.derive_subkey(b"visibooks-blob-download-v1"));
        let credential_cipher =
            credentials::CredentialCipher::from_subkey(confirm.derive_subkey(credentials::CREDENTIALS_KEY_PURPOSE));
        let default_blob_dir = std::env::temp_dir().join(format!("visibooks-blobs-{}", std::process::id()));
        Self {
            store,
            clock: Arc::new(Utc::now),
            confirm,
            dev_auth: false,
            webauth: None,
            entitlement: Arc::new(entitlement::AlwaysEntitled),
            inbox_domain: visibooks_domain::settings::DEFAULT_INBOX_DOMAIN.to_owned(),
            blobs: Arc::new(storage::LocalBlobStore::new(default_blob_dir, download_key)),
            credential_cipher,
            providers: Arc::new(provider::ProviderRegistry::default()),
            mailer: Arc::new(mailer::RecordingMailer::default()),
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
        read_only: bool,
    },
    /// Background workers. Never reachable from a request.
    System,
}

/// Maximum HTTP body size for command and MCP endpoints (32 MiB: accommodates
/// a 20 MiB attachment encoded as base64 plus JSON envelope overhead).
const MAX_COMMAND_BODY_BYTES: usize = 32 * 1024 * 1024;

pub fn router(state: AppState) -> Router {
    let webauth_router = state.webauth.as_ref().map(webauth::Auth::router);
    // SEAM(#78): Unauthenticated public invoice routes
    // (`/public/invoices/{token}/view`, `/public/invoices/{token}/pdf`,
    // `/public/pay/{token}`) and the AWS SES delivery webhook
    // (`/webhooks/ses`) land in #78.
    let mut app = Router::new()
        .route("/health", get(health))
        .route("/api/commands", get(list_commands))
        .route("/api/companies", get(list_companies).post(create_company))
        .route(
            "/api/companies/{company_id}/commands/{name}",
            post(run_command).layer(DefaultBodyLimit::max(MAX_COMMAND_BODY_BYTES)),
        )
        .route("/api/blobs/download", get(download_blob))
        .route(
            "/mcp",
            post(mcp::handle).layer(DefaultBodyLimit::max(MAX_COMMAND_BODY_BYTES)),
        )
        .with_state(state);
    if let Some(auth_routes) = webauth_router {
        app = app.merge(auth_routes);
    }
    app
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

#[derive(Serialize)]
struct CompanySummary {
    id: Uuid,
    name: String,
    base_currency: String,
    fiscal_year_start_month: i16,
    role: Role,
    permissions: RolePermissions,
}

async fn list_companies(State(state): State<AppState>, actor: auth::Authenticated) -> Response {
    let Actor::Person { person_id } = actor.0 else {
        return error_response(&CommandError::Forbidden("only a person can list companies".into()));
    };
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return error_response(&e.into()),
    };
    let rows = match access::companies_for(&mut tx, person_id).await {
        Ok(rows) => rows,
        Err(e) => {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
    };
    tx.rollback().await.ok();
    let companies: Vec<CompanySummary> = rows
        .into_iter()
        .map(|(c, role)| CompanySummary {
            id: c.id,
            name: c.name,
            base_currency: c.base_currency,
            fiscal_year_start_month: c.fiscal_year_start_month,
            role,
            permissions: permissions_for_role(role),
        })
        .collect();
    let revision = hex::encode(Sha256::digest(
        serde_json::to_vec(&companies).expect("serialize company list"),
    ));
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "revision": revision, "companies": companies })),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCompanyRequest {
    pub name: String,
    pub base_currency: Option<String>,
    pub fiscal_year_start_month: Option<i16>,
}

async fn create_company(
    State(state): State<AppState>,
    actor: auth::Authenticated,
    Json(req): Json<CreateCompanyRequest>,
) -> Response {
    let Actor::Person { person_id } = actor.0 else {
        return error_response(&CommandError::Forbidden("only a person can create a company".into()));
    };
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return error_response(&CommandError::Invalid("name must be 1-200 characters".into()));
    }
    let currency = match req.base_currency.as_deref() {
        Some(c) => {
            let trimmed = c.trim();
            if trimmed.len() != 3 || !trimmed.bytes().all(|b| b.is_ascii_uppercase()) {
                return error_response(&CommandError::Invalid(
                    "base_currency must be a 3-letter uppercase ISO code (e.g. USD)".into(),
                ));
            }
            trimmed
        }
        None => "USD",
    };
    let fiscal_month = req.fiscal_year_start_month.unwrap_or(1);
    if !(1..=12).contains(&fiscal_month) {
        return error_response(&CommandError::Invalid(
            "fiscal_year_start_month must be between 1 and 12".into(),
        ));
    }

    let now = (state.clock)();
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return error_response(&e.into()),
    };
    let person = match access::get_person(&mut tx, person_id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            tx.rollback().await.ok();
            return error_response(&CommandError::Forbidden("person not found".into()));
        }
        Err(e) => {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
    };
    tx.rollback().await.ok();

    if let Err(err) = check_entitlement(&state, Some(&person.subject), false).await {
        return error_response(&err);
    }

    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return error_response(&e.into()),
    };
    let company = match access::create_company_with_options(&mut tx, name, currency, fiscal_month, person_id, now).await
    {
        Ok(c) => c,
        Err(e) => {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
    };
    if let Err(e) = sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
        .bind(company.id.to_string())
        .execute(&mut *tx)
        .await
    {
        tx.rollback().await.ok();
        return error_response(&CommandError::from(e));
    }
    let payload = json!({
        "name": company.name,
        "base_currency": company.base_currency,
        "fiscal_year_start_month": company.fiscal_year_start_month,
    });
    if let Err(e) = events::append(
        &mut tx,
        NewEvent {
            company_id: company.id,
            kind: "company.created",
            entity_id: Some(company.id),
            actor_kind: ActorKind::Person,
            actor_id: Some(person_id),
            command: None,
            mutation_decision_id: None,
            payload: &payload,
            at: now,
        },
    )
    .await
    {
        tx.rollback().await.ok();
        return error_response(&e.into());
    }
    if let Err(e) = tx.commit().await {
        return error_response(&CommandError::from(e));
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "company": company,
            "role": Role::Owner,
            "permissions": permissions_for_role(Role::Owner),
        })),
    )
        .into_response()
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

pub(crate) async fn check_entitlement(
    state: &AppState,
    subject: Option<&str>,
    allowed_in_read_only: bool,
) -> Result<Option<String>, CommandError> {
    if !state.entitlement.requires_subject() {
        return Ok(None);
    }
    let res = match subject {
        Some(sub) => state.entitlement.check(sub).await,
        None => Err(entitlement::EntitlementError::MissingSubject),
    };
    match res {
        Ok(status) => Ok(status.plan_name().map(str::to_owned)),
        Err(err) => {
            if allowed_in_read_only {
                tracing::warn!(error = %err, "entitlement unavailable; allowing read-only command");
                Ok(None)
            } else {
                tracing::error!(error = %err, "entitlement unavailable; refusing write command");
                Err(CommandError::EntitlementUnavailable)
            }
        }
    }
}

#[derive(Deserialize)]
struct DownloadQuery {
    token: Option<String>,
}

async fn download_blob(State(state): State<AppState>, Query(q): Query<DownloadQuery>) -> Response {
    let Some(token) = q.token.as_deref().filter(|t| !t.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "missing_download_token", "message": "download token is required" } })),
        )
            .into_response();
    };
    let now = (state.clock)();
    let verified = match state.blobs.verify_download_token(token, now) {
        Ok(v) => v,
        Err(storage::DownloadTokenError::Unsupported) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": { "code": "not_found", "message": "local blob downloads are not enabled" } })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": { "code": e.code(), "message": e.to_string() } })),
            )
                .into_response();
        }
    };
    let bytes = match state.blobs.get(&verified.key).await {
        Ok(Some(b)) => b,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": { "code": "not_found", "message": "blob not found" } })),
            )
                .into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to read blob for download");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
            )
                .into_response();
        }
    };
    let safe_name = sanitize_content_disposition_filename(&verified.filename);
    let disposition = format!("attachment; filename=\"{safe_name}\"");
    let content_type = HeaderValue::from_str(&verified.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let content_disposition =
        HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, content_disposition),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        bytes,
    )
        .into_response()
}

pub fn error_response(e: &CommandError) -> Response {
    if let CommandError::Internal(err) = e {
        tracing::error!(error = ?err, "command failed");
    }
    let message = match e {
        CommandError::Internal(_) => "internal error".to_owned(),
        other => other.to_string(),
    };
    let mut err = json!({ "code": e.code(), "message": message });
    if let Some(extra) = e.extra()
        && let Some(obj) = err.as_object_mut()
    {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    if let Some(decision) = e.decision() {
        err["decision"] = json!(decision);
    }
    (e.status(), Json(json!({ "error": err }))).into_response()
}

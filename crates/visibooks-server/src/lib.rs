//! The VisiBooks server: REST, MCP and background workers over one command
//! registry. See `commands/mod.rs` for how a command runs.

pub mod auth;
pub mod billing_plan_worker;
pub mod books_v1_api;
pub mod commands;
pub mod confirm;
pub mod credentials;
pub mod daily_digest_worker;
pub mod digest_reply;
pub mod digest_settings;
pub mod email_ingest;
pub mod entitlement;
pub mod expo_push;
pub mod health_snapshot_worker;
pub mod http_resilience;
pub mod idempotency_purge_worker;
pub mod inbox_render;
pub mod invariants;
pub mod mailer;
pub mod mcp;
pub mod narrative_selector;
pub mod notifications;
pub mod organisations;
pub mod outbound;
pub mod outbox;
pub mod payvy_api;
pub mod provider;
pub mod public_invoice;
pub mod push_outbox;
pub mod receipt_extraction_worker;
pub mod receipt_extractor;
pub mod reminder_worker;
pub mod scheduler_worker;
pub mod ses_webhook;
pub mod statement_scheduler;
pub mod storage;
pub mod stripe_connect;
mod stripe_connect_checkout;
pub mod stripe_payouts;
pub mod suite_membership;
pub mod tax_api;
pub mod webhook_client;
pub mod webhook_worker;
pub mod weekly_health_digest_worker;

use std::collections::HashMap;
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
use visibooks_domain::organisation::{OrgRole, effective_hosted_role};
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
    /// Suite organisations client for hosted installs. `None` on self-hosted
    /// installs.
    pub organisations: Option<Arc<organisations::OrganisationsClient>>,
    /// Inbound suite membership webhook configuration (hosted installs only).
    /// When `None` (or self-hosted), the webhook route is not mounted.
    pub membership_webhook: Option<Arc<suite_membership::WebhookConfig>>,
    /// Public origin (`scheme://host[:port]`) of this VisiBooks server, used to
    /// build `open_url` for suite organisation invitations when HTTPS.
    pub public_origin: Option<String>,
    /// Stripe Connect payout reader (defaults to [`stripe_payouts::UnconfiguredStripePayouts`]).
    pub stripe_payouts: Arc<dyn stripe_payouts::StripePayouts>,
    /// Stripe Connect onboarding client (defaults to [`stripe_connect::UnconfiguredStripeConnect`]).
    pub stripe_connect: Arc<dyn stripe_connect::StripeConnect>,
    /// Configured return/refresh URL for Stripe Connect onboarding Account Links.
    pub stripe_connect_return_url: Option<String>,
    /// Inbound Stripe Connect webhook signature verification config.
    pub stripe_connect_webhook: Option<Arc<stripe_connect::StripeConnectWebhookConfig>>,
    /// Inbound AWS SES SNS webhook configuration (signature verifier + HTTP seam).
    pub ses_webhook: ses_webhook::SesWebhookConfig,
    /// HMAC-SHA256 key signing 90-day public pause-reminders links (#79).
    pub pause_reminders_key: public_invoice::PauseRemindersKey,
    /// Outbound HTTP + DNS transport for books webhooks (#85).
    pub webhook_http: Arc<dyn webhook_client::WebhookHttpClient>,
    /// Configured Payvy inbound email domain (e.g. `in.payvy.example`). `None`
    /// until explicitly configured; never hard-coded (#97).
    pub payvy_inbound_domain: Option<String>,
    /// Outbound Expo mobile push transport (defaults to [`expo_push::DisabledExpoPush`]).
    pub expo_push: Arc<dyn expo_push::ExpoPush>,
    /// Inbound email ingest webhook configuration (shared secret + own sending
    /// domains). `None` disables `POST /webhooks/books/email_ingest/{token}` (#100).
    pub email_ingest: Option<Arc<email_ingest::EmailIngestConfig>>,
    /// HMAC-SHA256 key signing expiring public digest-settings links & CSRF tokens (#126).
    pub digest_settings_key: digest_settings::DigestSettingsKey,
    /// Optional model reader for ambiguous daily digest email replies (disabled by default, #126).
    pub digest_reply_reader: Arc<dyn digest_reply::DigestReplyReader>,
    /// PDF text-layer extractor for receipt documents (defaults to pure-Rust [`receipt_extractor::LopdfPdfText`]).
    pub receipt_pdf_text: Arc<dyn receipt_extractor::PdfText>,
    /// Cloud document OCR adapter for receipt documents (defaults to [`receipt_extractor::UnconfiguredOcr`]).
    pub receipt_ocr: Arc<dyn receipt_extractor::Ocr>,
    /// Image preprocessor run before fallback OCR (defaults to [`receipt_extractor::RustImagePreprocessor`]).
    pub receipt_image_preprocessor: Arc<dyn receipt_extractor::ImagePreprocessor>,
    /// Optional model selector for grounded P&L report narratives (unconfigured by default, #110).
    pub narrative_selector: Arc<dyn narrative_selector::NarrativeSelector>,
    /// Per-request HTTP timeouts (default + long-running endpoints, #274).
    pub http_timeouts: http_resilience::HttpTimeouts,
    /// Master outbound switch (`VISIBOOKS_OUTBOUND`, #6). Defaults to `On` for
    /// tests and local development; deployed config defaults it to `off`.
    pub outbound: outbound::OutboundMode,
    /// Retention window in days for command-dispatcher idempotency receipts (#276).
    pub idempotency_retention_days: i64,
}

impl AppState {
    pub fn new(store: Store, confirm: confirm::ConfirmKey) -> Self {
        let download_key =
            storage::DownloadSigningKey::from_subkey(confirm.derive_subkey(b"visibooks-blob-download-v1"));
        let credential_cipher =
            credentials::CredentialCipher::from_subkey(confirm.derive_subkey(credentials::CREDENTIALS_KEY_PURPOSE));
        let pause_reminders_key =
            public_invoice::PauseRemindersKey::from_subkey(confirm.derive_subkey(b"visibooks-pause-reminders-v1"));
        let digest_settings_key =
            digest_settings::DigestSettingsKey::from_subkey(confirm.derive_subkey(b"visibooks-digest-settings-v1"));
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
            organisations: None,
            membership_webhook: None,
            public_origin: None,
            stripe_payouts: Arc::new(stripe_payouts::UnconfiguredStripePayouts),
            stripe_connect: Arc::new(stripe_connect::UnconfiguredStripeConnect),
            stripe_connect_return_url: None,
            stripe_connect_webhook: None,
            ses_webhook: ses_webhook::SesWebhookConfig::disabled(),
            pause_reminders_key,
            webhook_http: Arc::new(webhook_client::RecordingWebhookHttpClient::new()),
            payvy_inbound_domain: None,
            expo_push: Arc::new(expo_push::DisabledExpoPush),
            email_ingest: None,
            digest_settings_key,
            digest_reply_reader: Arc::new(digest_reply::DisabledDigestReplyReader),
            receipt_pdf_text: Arc::new(receipt_extractor::LopdfPdfText),
            receipt_ocr: Arc::new(receipt_extractor::UnconfiguredOcr),
            receipt_image_preprocessor: Arc::new(receipt_extractor::RustImagePreprocessor),
            narrative_selector: Arc::new(narrative_selector::UnconfiguredNarrativeSelector),
            http_timeouts: http_resilience::HttpTimeouts::default(),
            outbound: outbound::OutboundMode::default(),
            idempotency_retention_days: visibooks_domain::payvy::DEFAULT_COMMAND_IDEMPOTENCY_RETENTION_DAYS,
        }
    }

    /// Whether this server is running in hosted suite mode (an issuer or
    /// organisations provider is configured).
    pub fn is_hosted(&self) -> bool {
        self.organisations.is_some() || self.webauth.is_some()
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
    let hosted = state.is_hosted();
    let mount_membership_webhook = hosted && state.membership_webhook.is_some();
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
        .route("/public/invoices/{token}/view", get(public_invoice::view))
        .route("/public/invoices/{token}/pdf", get(public_invoice::pdf))
        .route(
            "/public/invoices/{token}/pause_reminders",
            get(public_invoice::pause_reminders_confirm).post(public_invoice::pause_reminders),
        )
        .route("/public/pay/{token}", get(public_invoice::pay))
        .route("/public/pay/{token}/checkout", post(public_invoice::create_checkout))
        .route("/public/pay/{token}/success", get(public_invoice::success))
        .route(
            "/public/books/digest/{token}",
            get(digest_settings::show).post(digest_settings::update),
        )
        .route(
            stripe_connect::STRIPE_CONNECT_WEBHOOK_PATH,
            post(stripe_connect::handle_webhook)
                .layer(DefaultBodyLimit::max(stripe_connect::MAX_STRIPE_WEBHOOK_BODY_BYTES)),
        )
        .route(
            ses_webhook::SES_WEBHOOK_PATH,
            post(ses_webhook::handle_webhook).layer(DefaultBodyLimit::max(ses_webhook::MAX_SES_WEBHOOK_BODY_BYTES)),
        )
        .route(
            email_ingest::EMAIL_INGEST_WEBHOOK_PATH,
            post(email_ingest::handle_webhook).layer(DefaultBodyLimit::max(email_ingest::MAX_EMAIL_INGEST_BODY_BYTES)),
        )
        .merge(payvy_api::routes())
        .merge(books_v1_api::routes())
        .merge(tax_api::routes());
    if mount_membership_webhook {
        app = app.route(
            suite_membership::MEMBERSHIP_WEBHOOK_PATH,
            post(suite_membership::handle_webhook)
                .layer(DefaultBodyLimit::max(suite_membership::MAX_WEBHOOK_BODY_BYTES)),
        );
    }
    if hosted {
        app = app
            .route(
                "/invitations/accept",
                get(suite_membership::handle_invitation_accept_query),
            )
            .route(
                "/invitations/{invitation_id}",
                get(suite_membership::handle_invitation_link),
            )
            .route(
                "/api/invitations/{invitation_id}/accept",
                post(suite_membership::handle_invitation_accept_post),
            );
    }
    let timeouts = state.http_timeouts;
    let mut app = app.with_state(state);
    if let Some(auth_routes) = webauth_router {
        app = app.merge(auth_routes);
    }
    app.layer(axum::middleware::from_fn_with_state(
        timeouts,
        http_resilience::request_timeout_middleware,
    ))
    .layer(axum::middleware::from_fn(http_resilience::request_id_middleware))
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
    #[serde(skip_serializing_if = "Option::is_none")]
    organisation_id: Option<Uuid>,
    role: Role,
    permissions: RolePermissions,
}

async fn list_companies(State(state): State<AppState>, actor: auth::Authenticated) -> Response {
    let Actor::Person { person_id } = actor.0 else {
        return error_response(&CommandError::Forbidden("only a person can list companies".into()));
    };
    let rows: Vec<(access::Company, Role)> = if state.is_hosted() {
        let now = (state.clock)();
        let Some(org_client) = state.organisations.as_ref() else {
            return error_response(&CommandError::OrganisationsUnavailable);
        };
        let mut tx = match state.store.begin_unscoped().await {
            Ok(tx) => tx,
            Err(e) => return error_response(&e.into()),
        };
        let person = match access::get_person(&mut tx, person_id).await {
            Ok(p) => p,
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };
        tx.rollback().await.ok();
        let Some(person) = person else {
            return companies_list_response(Vec::new());
        };

        let (enabled_list, truncated) = match org_client
            .list_organisations_with_truncation(&person.subject, now)
            .await
        {
            Ok(answer) => answer,
            Err(err) => {
                tracing::error!(error = %err, "failed to list suite organisations");
                return error_response(&CommandError::OrganisationsUnavailable);
            }
        };
        let mut enabled_orgs: HashMap<Uuid, OrgRole> = enabled_list
            .into_iter()
            .filter(|m| m.app_enabled)
            .map(|m| (m.organisation_id, m.role))
            .collect();
        let org_ids: Vec<Uuid> = enabled_orgs.keys().copied().collect();

        let mut tx = match state.store.begin_unscoped().await {
            Ok(tx) => tx,
            Err(e) => return error_response(&e.into()),
        };
        let candidates = match access::hosted_candidate_companies(&mut tx, person_id, &org_ids).await {
            Ok(rows) => rows,
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };
        tx.rollback().await.ok();

        // The suite lists at most 20 organisations per person. When the answer
        // is full, a granted company (an outside accountant's client, say) may
        // sit in an organisation the list left out: check those one by one
        // rather than hiding companies the person can open.
        if truncated {
            let missing: std::collections::BTreeSet<Uuid> = candidates
                .iter()
                .filter(|(_, grant)| grant.is_some())
                .filter_map(|(c, _)| c.organisation_id)
                .filter(|org_id| !enabled_orgs.contains_key(org_id))
                .collect();
            for org_id in missing {
                match org_client.membership(&person.subject, org_id, now).await {
                    Ok(Some(m)) if m.app_enabled => {
                        enabled_orgs.insert(org_id, m.role);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::error!(error = %err, organisation_id = %org_id, "organisations membership check failed");
                        return error_response(&CommandError::OrganisationsUnavailable);
                    }
                }
            }
        }

        candidates
            .into_iter()
            .filter_map(|(c, grant_role)| {
                let role = match c.organisation_id {
                    Some(org_id) => effective_hosted_role(enabled_orgs.get(&org_id).copied(), grant_role),
                    None => grant_role,
                }?;
                Some((c, role))
            })
            .collect()
    } else {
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
        rows
    };

    let companies: Vec<CompanySummary> = rows
        .into_iter()
        .map(|(c, role)| CompanySummary {
            id: c.id,
            name: c.name,
            base_currency: c.base_currency,
            fiscal_year_start_month: c.fiscal_year_start_month,
            organisation_id: c.organisation_id,
            role,
            permissions: permissions_for_role(role),
        })
        .collect();
    companies_list_response(companies)
}

fn companies_list_response(companies: Vec<CompanySummary>) -> Response {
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
    pub organisation_id: Option<Uuid>,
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

    let (target_org_id, created_role) = if state.is_hosted() {
        let Some(org_id) = req.organisation_id else {
            return error_response(&CommandError::refused(
                "organisation_id_required",
                "organisation_id is required when creating a company",
            ));
        };
        let Some(org_client) = state.organisations.as_ref() else {
            return error_response(&CommandError::OrganisationsUnavailable);
        };
        let membership = match org_client.membership(&person.subject, org_id, now).await {
            Ok(m) => m,
            Err(err) => {
                tracing::error!(error = %err, organisation_id = %org_id, "organisations membership check failed during company create");
                return error_response(&CommandError::OrganisationsUnavailable);
            }
        };
        let Some(m) = membership.filter(|m| m.app_enabled) else {
            return error_response(&CommandError::Forbidden(
                "you must be an owner or admin of an organisation with VisiBooks enabled to create a company".into(),
            ));
        };
        if !m.role.can_manage_companies() {
            return error_response(&CommandError::Forbidden(
                "only an organisation owner or admin can create a company".into(),
            ));
        }
        let role = m
            .role
            .computed_company_role()
            .expect("org owner or admin always maps to a computed role");
        (Some(org_id), role)
    } else {
        if req.organisation_id.is_some() {
            return error_response(&CommandError::Invalid(
                "organisation_id is only supported on hosted installations".into(),
            ));
        }
        (None, Role::Owner)
    };

    if let Err(err) = check_entitlement(&state, Some(&person.subject), false).await {
        return error_response(&err);
    }

    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return error_response(&e.into()),
    };
    let company = match target_org_id {
        Some(org_id) => {
            access::create_company_in_organisation(&mut tx, name, currency, fiscal_month, org_id, now).await
        }
        None => access::create_company_with_options(&mut tx, name, currency, fiscal_month, person_id, now).await,
    };
    let company = match company {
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
    let mut payload = json!({
        "name": company.name,
        "base_currency": company.base_currency,
        "fiscal_year_start_month": company.fiscal_year_start_month,
    });
    if let Some(org_id) = company.organisation_id {
        payload["organisation_id"] = json!(org_id);
    }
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
            run_id: None,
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
            "role": created_role,
            "permissions": permissions_for_role(created_role),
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
    #[serde(default)]
    pub run_id: Option<Uuid>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

pub(crate) fn extract_run_id_header(headers: &axum::http::HeaderMap) -> Result<Option<Uuid>, CommandError> {
    let Some(raw) = headers.get("x-visibooks-run-id") else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| CommandError::Invalid("X-VisiBooks-Run-Id header must be valid UTF-8".into()))?
        .trim();
    if s.is_empty() {
        return Ok(None);
    }
    let id = Uuid::parse_str(s).map_err(|_| CommandError::Invalid("X-VisiBooks-Run-Id must be a valid UUID".into()))?;
    Ok(Some(id))
}

async fn run_command(
    State(state): State<AppState>,
    actor: auth::Authenticated,
    Path((company_id, name)): Path<(Uuid, String)>,
    headers: axum::http::HeaderMap,
    Json(req): Json<CommandRequest>,
) -> Response {
    let header_run_id = match extract_run_id_header(&headers) {
        Ok(id) => id,
        Err(e) => return error_response(&e),
    };
    let run_id = match (req.run_id, header_run_id) {
        (Some(a), Some(b)) if a != b => {
            return error_response(&CommandError::Invalid(
                "run_id in request body and X-VisiBooks-Run-Id header disagree".into(),
            ));
        }
        (Some(a), _) => Some(a),
        (None, b) => b,
    };
    let header_key = match headers.get("idempotency-key") {
        None => None,
        Some(raw) => match raw.to_str() {
            Ok(s) => Some(s.to_owned()),
            Err(_) => {
                return error_response(&CommandError::Invalid(
                    "Idempotency-Key header must be valid UTF-8".into(),
                ));
            }
        },
    };
    let idempotency_key = match (req.idempotency_key, header_key) {
        (Some(body_k), Some(hdr_k)) => {
            if body_k.trim() != hdr_k.trim() {
                return error_response(&CommandError::Invalid(
                    "idempotency_key in request body and Idempotency-Key header disagree".into(),
                ));
            }
            Some(body_k)
        }
        (Some(k), None) | (None, Some(k)) => Some(k),
        (None, None) => None,
    };
    let input = if req.input.is_null() { json!({}) } else { req.input };
    let mode = if req.preview {
        Mode::Preview
    } else {
        Mode::Commit {
            confirm_token: req.confirm_token,
        }
    };
    match commands::run_with_options(
        &state,
        &actor.0,
        company_id,
        &name,
        input,
        mode,
        run_id,
        idempotency_key.as_deref(),
    )
    .await
    {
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
        if visibooks_store::is_statement_timeout_anyhow(err) {
            tracing::warn!(error = ?err, "database statement timed out");
        } else {
            tracing::error!(error = ?err, "command failed");
        }
    }
    let message = match e {
        CommandError::Internal(err) if visibooks_store::is_statement_timeout_anyhow(err) => {
            "database statement timed out".to_owned()
        }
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

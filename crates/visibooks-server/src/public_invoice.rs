//! Unauthenticated public invoice routes keyed by `invoices.payment_token`
//! (issue #78):
//! - `GET /public/invoices/{token}/view`
//! - `GET /public/invoices/{token}/pdf`
//! - `GET /public/pay/{token}`
//! - `POST /public/pay/{token}/checkout`
//! - `GET /public/pay/{token}/success`
//!
//! Security model:
//! - Every route resolves the exact token through the narrow SELECT-only
//!   `invoices_payment_token_lookup` RLS policy (`visibooks.payment_token`),
//!   never by disabling RLS broadly.
//! - Unknown, empty, or draft tokens return a plain `404 Not Found` that
//!   reveals nothing about any invoice or company.
//! - Voided invoices return `410 Gone`.
//! - All HTML responses escape every interpolated value and include
//!   `noindex, nofollow` and `Referrer-Policy: no-referrer`.

use std::fmt;
use std::net::IpAddr;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::sanitize_content_disposition_filename;
use visibooks_domain::invoice::InvoiceStatus;
use visibooks_domain::public_invoice::{
    PublicInvoiceLine, PublicInvoiceMode, PublicInvoicePageInput, render_pause_reminders_confirm_page,
    render_public_invoice_page, render_reminders_paused_page, render_success_page, render_voided_page,
};
use visibooks_domain::reminder::PAUSE_REMINDERS_TTL_DAYS;
use visibooks_domain::stripe_connect::{is_available, resolve_checkout_payment_method_types};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{access, contacts, invoices, settings};

use crate::AppState;
use crate::commands::invoice as invoice_cmd;
use crate::stripe_connect::{CreateCheckoutSessionRequest, StripeConnectError};

const MAX_TOKEN_LEN: usize = 256;
const MAX_USER_AGENT_CHARS: usize = 200;

static X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");

struct LoadedPublicInvoice {
    company_id: Uuid,
    company_name: String,
    invoice: invoices::Invoice,
    contact: contacts::Contact,
    lines: Vec<invoices::InvoiceLine>,
    tax_rate_label: Option<String>,
    company_settings: settings::CompanySettings,
}

enum LookupError {
    NotFound,
    Internal(anyhow::Error),
}

async fn resolve_token(state: &AppState, raw_token: &str) -> Result<invoices::PublicInvoiceRef, LookupError> {
    let token = raw_token.trim();
    if token.is_empty() || token.len() > MAX_TOKEN_LEN {
        return Err(LookupError::NotFound);
    }
    let mut tx = state.store.begin_unscoped().await.map_err(LookupError::Internal)?;
    let found = invoices::find_company_by_payment_token(&mut tx, token)
        .await
        .map_err(LookupError::Internal)?;
    tx.rollback().await.ok();
    found.ok_or(LookupError::NotFound)
}

async fn load_public_invoice(
    state: &AppState,
    raw_token: &str,
) -> Result<(LoadedPublicInvoice, visibooks_store::Tx), LookupError> {
    let public_ref = resolve_token(state, raw_token).await?;
    let mut tx = state
        .store
        .begin(public_ref.company_id)
        .await
        .map_err(LookupError::Internal)?;

    let Some(found) = invoices::get_by_id(&mut tx, public_ref.invoice_id)
        .await
        .map_err(LookupError::Internal)?
    else {
        tx.rollback().await.ok();
        return Err(LookupError::NotFound);
    };

    // Never expose unpublished draft invoices on unauthenticated public URLs.
    if found.invoice.status == InvoiceStatus::Draft {
        tx.rollback().await.ok();
        return Err(LookupError::NotFound);
    }

    let Some(company) = access::get_company(&mut tx, public_ref.company_id)
        .await
        .map_err(LookupError::Internal)?
    else {
        tx.rollback().await.ok();
        return Err(LookupError::NotFound);
    };

    let Some(contact) = contacts::get_by_id(&mut tx, found.invoice.contact_id)
        .await
        .map_err(LookupError::Internal)?
    else {
        tx.rollback().await.ok();
        return Err(LookupError::NotFound);
    };

    let lines = invoices::list_lines(&mut tx, found.invoice.id)
        .await
        .map_err(LookupError::Internal)?;
    let tax_rate_label = invoice_cmd::resolve_tax_rate_label_in_tx(&mut tx, &found.invoice, &lines)
        .await
        .map_err(LookupError::Internal)?;
    let company_settings = settings::get_or_default(&mut tx, public_ref.company_id)
        .await
        .map_err(LookupError::Internal)?;

    Ok((
        LoadedPublicInvoice {
            company_id: public_ref.company_id,
            company_name: company.name,
            invoice: found.invoice,
            contact,
            lines,
            tax_rate_label,
            company_settings,
        },
        tx,
    ))
}

fn plain_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        "Invoice not found",
    )
        .into_response()
}

fn plain_internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        "Internal error",
    )
        .into_response()
}

fn html_response(status: StatusCode, html: String) -> Response {
    (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        html,
    )
        .into_response()
}

fn extract_client_ip(headers: &HeaderMap) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next()
        && let Ok(ip) = first.trim().parse::<IpAddr>()
    {
        return ip.to_string();
    }
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok())
        && let Ok(ip) = real_ip.trim().parse::<IpAddr>()
    {
        return ip.to_string();
    }
    "unknown".to_owned()
}

fn extract_user_agent(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::USER_AGENT)?.to_str().ok()?;
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_USER_AGENT_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn public_origin(state: &AppState) -> String {
    let raw = state
        .public_origin
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&state.mailer.config().public_origin);
    raw.trim().trim_end_matches('/').to_owned()
}

fn render_loaded_page(loaded: &LoadedPublicInvoice, token: &str, mode: PublicInvoiceMode) -> String {
    let number = loaded.invoice.invoice_number.as_deref().unwrap_or("Draft");
    let page_lines: Vec<PublicInvoiceLine> = loaded
        .lines
        .iter()
        .map(|l| PublicInvoiceLine {
            description: l.description.clone(),
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
        })
        .collect();
    let online_available = is_available(
        loaded.company_settings.stripe_connect_account_id.as_deref(),
        loaded.company_settings.online_payments_enabled,
    );
    let pay_url = format!("/public/pay/{token}");
    let checkout_url = format!("/public/pay/{token}/checkout");
    let pdf_url = format!("/public/invoices/{token}/pdf");

    render_public_invoice_page(
        &PublicInvoicePageInput {
            company_name: &loaded.company_name,
            invoice_number: number,
            status: loaded.invoice.status,
            issue_date: loaded.invoice.issue_date,
            due_date: loaded.invoice.due_date,
            currency: &loaded.invoice.currency,
            contact_name: &loaded.contact.name,
            subtotal_cents: loaded.invoice.subtotal_cents,
            discount_cents: loaded.invoice.discount_cents,
            tax_cents: loaded.invoice.tax_cents,
            tax_rate_label: loaded.tax_rate_label.as_deref(),
            total_cents: loaded.invoice.total_cents,
            amount_paid_cents: loaded.invoice.amount_paid_cents,
            balance_due_cents: loaded.invoice.balance_due_cents,
            notes: loaded.invoice.notes.as_deref(),
            lines: &page_lines,
            online_payments_available: online_available,
            pay_url: &pay_url,
            checkout_url: &checkout_url,
            pdf_url: &pdf_url,
        },
        mode,
    )
}

/// `GET /public/invoices/{token}/view`
pub async fn view(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> Response {
    let (loaded, mut tx) = match load_public_invoice(&state, &token).await {
        Ok(pair) => pair,
        Err(LookupError::NotFound) => return plain_not_found(),
        Err(LookupError::Internal(err)) => {
            tracing::error!(error = ?err, "failed to load public invoice view");
            return plain_internal_error();
        }
    };

    if loaded.invoice.status == InvoiceStatus::Void {
        tx.rollback().await.ok();
        return html_response(StatusCode::GONE, render_voided_page());
    }

    let now = (state.clock)();
    let client_ip = extract_client_ip(&headers);
    let user_agent = extract_user_agent(&headers);

    // Record `invoice_viewed` at most once per IP per hour.
    let should_record = match events::has_recent_invoice_view(&mut tx, loaded.invoice.id, &client_ip, now).await {
        Ok(recent) => !recent,
        Err(err) => {
            tracing::warn!(error = ?err, invoice_id = %loaded.invoice.id, "failed checking recent invoice_viewed");
            false
        }
    };

    if should_record {
        let append_res = events::append(
            &mut tx,
            NewEvent {
                company_id: loaded.company_id,
                kind: "invoice_viewed",
                entity_id: Some(loaded.invoice.id),
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({
                    "invoice_id": loaded.invoice.id,
                    "invoice_number": loaded.invoice.invoice_number,
                    "ip_address": client_ip,
                    "user_agent": user_agent,
                }),
                at: now,
            },
        )
        .await;
        match append_res {
            Ok(_) => {
                if let Err(err) = tx.commit().await {
                    tracing::warn!(error = ?err, invoice_id = %loaded.invoice.id, "failed committing invoice_viewed");
                }
            }
            Err(err) => {
                tx.rollback().await.ok();
                tracing::warn!(error = ?err, invoice_id = %loaded.invoice.id, "failed recording invoice_viewed");
            }
        }
    } else {
        tx.rollback().await.ok();
    }

    let clean_token = loaded.invoice.payment_token.as_deref().unwrap_or(token.trim());
    html_response(
        StatusCode::OK,
        render_loaded_page(&loaded, clean_token, PublicInvoiceMode::View),
    )
}

/// `GET /public/invoices/{token}/pdf`
pub async fn pdf(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let (loaded, mut tx) = match load_public_invoice(&state, &token).await {
        Ok(pair) => pair,
        Err(LookupError::NotFound) => return plain_not_found(),
        Err(LookupError::Internal(err)) => {
            tracing::error!(error = ?err, "failed to load public invoice pdf");
            return plain_internal_error();
        }
    };

    if loaded.invoice.status == InvoiceStatus::Void {
        tx.rollback().await.ok();
        return (
            StatusCode::GONE,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                ),
                (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
                (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            ],
            "This invoice has been voided",
        )
            .into_response();
    }

    let rendered = invoice_cmd::render_public_invoice_pdf_in_tx(
        &mut tx,
        &loaded.company_name,
        &loaded.invoice,
        &loaded.contact,
        &loaded.lines,
    )
    .await;
    tx.rollback().await.ok();

    let (pdf_bytes, filename) = match rendered {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(error = ?err, invoice_id = %loaded.invoice.id, "failed rendering public invoice pdf");
            return plain_internal_error();
        }
    };

    let safe_name = sanitize_content_disposition_filename(&filename);
    let disposition = format!("inline; filename=\"{safe_name}\"");
    let content_disposition =
        HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("inline"));

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/pdf")),
            (header::CONTENT_DISPOSITION, content_disposition),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        pdf_bytes,
    )
        .into_response()
}

/// `GET /public/pay/{token}`
pub async fn pay(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let (loaded, tx) = match load_public_invoice(&state, &token).await {
        Ok(pair) => pair,
        Err(LookupError::NotFound) => return plain_not_found(),
        Err(LookupError::Internal(err)) => {
            tracing::error!(error = ?err, "failed to load public pay page");
            return plain_internal_error();
        }
    };
    tx.rollback().await.ok();

    if loaded.invoice.status == InvoiceStatus::Void {
        return html_response(StatusCode::GONE, render_voided_page());
    }

    let clean_token = loaded.invoice.payment_token.as_deref().unwrap_or(token.trim());
    html_response(
        StatusCode::OK,
        render_loaded_page(&loaded, clean_token, PublicInvoiceMode::Pay),
    )
}

/// `POST /public/pay/{token}/checkout`
pub async fn create_checkout(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> Response {
    let (loaded, tx) = match load_public_invoice(&state, &token).await {
        Ok(pair) => pair,
        Err(LookupError::NotFound) => return plain_not_found(),
        Err(LookupError::Internal(err)) => {
            tracing::error!(error = ?err, "failed to load invoice for checkout");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Internal error" })),
            )
                .into_response();
        }
    };
    // Release DB connection before calling Stripe's API.
    tx.rollback().await.ok();

    if loaded.invoice.status == InvoiceStatus::Void {
        return (
            StatusCode::GONE,
            Json(json!({ "error": "This invoice has been voided and is no longer payable." })),
        )
            .into_response();
    }

    if loaded.invoice.balance_due_cents <= Cents::ZERO {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "This invoice has already been paid in full." })),
        )
            .into_response();
    }

    if !is_available(
        loaded.company_settings.stripe_connect_account_id.as_deref(),
        loaded.company_settings.online_payments_enabled,
    ) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "Online payments are not enabled for this business" })),
        )
            .into_response();
    }

    let account_id = loaded
        .company_settings
        .stripe_connect_account_id
        .clone()
        .expect("checked by is_available");
    let clean_token = loaded
        .invoice
        .payment_token
        .as_deref()
        .unwrap_or(token.trim())
        .to_owned();
    let inv_number = loaded
        .invoice
        .invoice_number
        .clone()
        .unwrap_or_else(|| loaded.invoice.id.to_string());
    let origin = public_origin(&state);

    let payment_method_types: Vec<String> =
        resolve_checkout_payment_method_types(&loaded.company_settings.accepted_payment_methods)
            .into_iter()
            .map(str::to_owned)
            .collect();

    let req = CreateCheckoutSessionRequest {
        account_id,
        currency: loaded.invoice.currency.to_ascii_lowercase(),
        line_item_name: format!("Invoice {inv_number}"),
        unit_amount_cents: loaded.invoice.balance_due_cents,
        payment_method_types,
        request_three_d_secure: "any".to_owned(),
        application_fee_amount_cents: Cents::ZERO,
        invoice_id: loaded.invoice.id,
        company_id: loaded.company_id,
        customer_email: loaded
            .contact
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        success_url: format!("{origin}/public/pay/{clean_token}/success?session_id={{CHECKOUT_SESSION_ID}}"),
        cancel_url: format!("{origin}/public/pay/{clean_token}"),
    };

    let session = match state.stripe_connect.create_checkout_session(&req).await {
        Ok(s) => s,
        Err(StripeConnectError::NotConfigured) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Online payments are not configured on this server" })),
            )
                .into_response();
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                company_id = %loaded.company_id,
                invoice_id = %loaded.invoice.id,
                "Stripe Checkout Session creation failed"
            );
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "Unable to create checkout session" })),
            )
                .into_response();
        }
    };

    let now = (state.clock)();
    let client_ip = extract_client_ip(&headers);
    if let Ok(mut event_tx) = state.store.begin(loaded.company_id).await {
        let append_res = events::append(
            &mut event_tx,
            NewEvent {
                company_id: loaded.company_id,
                kind: "checkout_started",
                entity_id: Some(loaded.invoice.id),
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({
                    "invoice_id": loaded.invoice.id,
                    "invoice_number": loaded.invoice.invoice_number,
                    "amount_cents": loaded.invoice.balance_due_cents,
                    "session_id": session.id,
                    "ip_address": client_ip,
                }),
                at: now,
            },
        )
        .await;
        if append_res.is_ok() {
            let _ = event_tx.commit().await;
        } else {
            event_tx.rollback().await.ok();
        }
    }

    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
        ],
        Json(json!({
            "checkout_url": session.url,
            "session_id": session.id,
        })),
    )
        .into_response()
}

/// `GET /public/pay/{token}/success`
pub async fn success(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let (loaded, tx) = match load_public_invoice(&state, &token).await {
        Ok(pair) => pair,
        Err(LookupError::NotFound) => return plain_not_found(),
        Err(LookupError::Internal(err)) => {
            tracing::error!(error = ?err, "failed to load public success page");
            return plain_internal_error();
        }
    };
    tx.rollback().await.ok();

    if loaded.invoice.status == InvoiceStatus::Void {
        return html_response(StatusCode::GONE, render_voided_page());
    }

    let clean_token = loaded.invoice.payment_token.as_deref().unwrap_or(token.trim());
    let number = loaded.invoice.invoice_number.as_deref().unwrap_or("Invoice");
    let view_url = format!("/public/invoices/{clean_token}/view");
    let pdf_url = format!("/public/invoices/{clean_token}/pdf");

    html_response(
        StatusCode::OK,
        render_success_page(&loaded.company_name, number, &view_url, &pdf_url),
    )
}

// ── Signed pause-reminders tokens & public pause route (#79) ──────────────────

type HmacSha256 = Hmac<Sha256>;

const PAUSE_TOKEN_DOMAIN: &[u8] = b"visibooks-pause-reminders-token-v1\0";

/// HMAC-SHA256 signing key derived from [`crate::confirm::ConfirmKey`] for
/// 90-day signed `GET /public/invoices/{id}/pause_reminders?t=<token>` links.
#[derive(Clone)]
pub struct PauseRemindersKey([u8; 32]);

impl fmt::Debug for PauseRemindersKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PauseRemindersKey(<redacted>)")
    }
}

/// Verified claims inside a signed pause-reminders token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseRemindersClaims {
    pub company_id: Uuid,
    pub invoice_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseTokenError {
    Malformed,
    InvalidSignature,
    Expired,
}

#[derive(Serialize, Deserialize)]
struct PauseTokenPayload {
    c: Uuid,
    i: Uuid,
    exp: i64,
}

impl PauseRemindersKey {
    pub fn from_subkey(subkey: [u8; 32]) -> Self {
        Self(subkey)
    }

    fn sign(&self, payload_b64: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        mac.update(PAUSE_TOKEN_DOMAIN);
        mac.update(payload_b64.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// Mints a signed token valid for [`PAUSE_REMINDERS_TTL_DAYS`] (90 days).
    pub fn issue(&self, company_id: Uuid, invoice_id: Uuid, now: DateTime<Utc>) -> String {
        let exp = (now + Duration::days(PAUSE_REMINDERS_TTL_DAYS)).timestamp();
        let payload = PauseTokenPayload {
            c: company_id,
            i: invoice_id,
            exp,
        };
        let raw = serde_json::to_vec(&payload).expect("serialize pause token payload");
        let payload_b64 = URL_SAFE_NO_PAD.encode(raw);
        let sig = self.sign(&payload_b64);
        format!("{payload_b64}.{sig}")
    }

    /// Builds the full signed pause URL for inclusion in reminder emails.
    pub fn pause_url(&self, public_origin: &str, company_id: Uuid, invoice_id: Uuid, now: DateTime<Utc>) -> String {
        let origin = public_origin.trim().trim_end_matches('/');
        let token = self.issue(company_id, invoice_id, now);
        format!("{origin}/public/invoices/{invoice_id}/pause_reminders?t={token}")
    }

    pub fn verify(&self, token: &str, now: DateTime<Utc>) -> Result<PauseRemindersClaims, PauseTokenError> {
        let trimmed = token.trim();
        let (payload_b64, sig) = trimmed.split_once('.').ok_or(PauseTokenError::Malformed)?;
        if payload_b64.is_empty() || sig.is_empty() || sig.contains('.') {
            return Err(PauseTokenError::Malformed);
        }
        let want = self.sign(payload_b64);
        if !bool::from(want.as_bytes().ct_eq(sig.as_bytes())) {
            return Err(PauseTokenError::InvalidSignature);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| PauseTokenError::Malformed)?;
        let payload: PauseTokenPayload = serde_json::from_slice(&raw).map_err(|_| PauseTokenError::Malformed)?;
        if now.timestamp() > payload.exp {
            return Err(PauseTokenError::Expired);
        }
        let expires_at = DateTime::<Utc>::from_timestamp(payload.exp, 0).ok_or(PauseTokenError::Malformed)?;
        Ok(PauseRemindersClaims {
            company_id: payload.c,
            invoice_id: payload.i,
            expires_at,
        })
    }
}

#[derive(Deserialize)]
pub struct PauseRemindersQuery {
    pub t: Option<String>,
}

fn plain_forbidden(msg: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        msg,
    )
        .into_response()
}

/// Verifies the 90-day HMAC pause token and that it names the path invoice.
fn verify_pause_request(
    state: &AppState,
    raw_id: &str,
    q: &PauseRemindersQuery,
    now: DateTime<Utc>,
) -> Result<(PauseRemindersClaims, String), Response> {
    let Some(token) = q.t.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(plain_forbidden("This link has expired or is invalid."));
    };
    let claims = match state.pause_reminders_key.verify(token, now) {
        Ok(c) => c,
        Err(_) => return Err(plain_forbidden("This link has expired or is invalid.")),
    };
    let Ok(path_invoice_id) = raw_id.trim().parse::<Uuid>() else {
        return Err(plain_forbidden("Invalid token."));
    };
    if claims.invoice_id != path_invoice_id {
        return Err(plain_forbidden("Invalid token."));
    }
    Ok((claims, token.to_string()))
}

/// `GET /public/invoices/{id}/pause_reminders?t=<signed>`
///
/// Read-only: verifies the token and shows a confirmation page whose button
/// POSTs back to the same URL. Opening the link (as mail scanners do) never
/// pauses reminders. Already-paused invoices show the paused page.
pub async fn pause_reminders_confirm(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(q): Query<PauseRemindersQuery>,
) -> Response {
    let now = (state.clock)();
    let (claims, token) = match verify_pause_request(&state, &raw_id, &q, now) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut tx = match state.store.begin(claims.company_id).await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed opening company tx for public pause_reminders");
            return plain_internal_error();
        }
    };
    let inv = invoices::get_by_id(&mut tx, claims.invoice_id)
        .await
        .map(|found| found.map(|w| w.invoice));
    tx.rollback().await.ok();
    let inv = match inv {
        Ok(Some(inv)) => inv,
        Ok(None) => return plain_not_found(),
        Err(err) => {
            tracing::error!(error = ?err, "failed loading invoice for public pause_reminders");
            return plain_internal_error();
        }
    };
    if inv.status == InvoiceStatus::Draft {
        return plain_not_found();
    }
    if inv.status == InvoiceStatus::Void {
        return html_response(StatusCode::GONE, render_voided_page());
    }
    let number = inv.invoice_number.as_deref().unwrap_or("Invoice");
    if inv.reminders_paused {
        return html_response(StatusCode::OK, render_reminders_paused_page(number));
    }
    let action = format!(
        "/public/invoices/{}/pause_reminders?t={}",
        inv.id,
        urlencoding_component(&token)
    );
    html_response(StatusCode::OK, render_pause_reminders_confirm_page(number, &action))
}

/// Pause tokens are URL-safe base64 plus `.`, so only defensively escape.
fn urlencoding_component(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect()
}

/// `POST /public/invoices/{id}/pause_reminders?t=<signed>`
///
/// Verifies the 90-day HMAC token, confirms it matches the path invoice ID,
/// pauses reminders on that invoice inside its company-scoped RLS transaction,
/// and records `reminders_paused_by_recipient`. Idempotent. The rendered HTML
/// page never claims that anyone was notified.
pub async fn pause_reminders(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(q): Query<PauseRemindersQuery>,
) -> Response {
    let now = (state.clock)();
    let (claims, _token) = match verify_pause_request(&state, &raw_id, &q, now) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut tx = match state.store.begin(claims.company_id).await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed opening company tx for public pause_reminders");
            return plain_internal_error();
        }
    };

    let inv = match invoices::get_for_update(&mut tx, claims.invoice_id).await {
        Ok(Some(inv)) => inv,
        Ok(None) => {
            tx.rollback().await.ok();
            return plain_not_found();
        }
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, "failed loading invoice for public pause_reminders");
            return plain_internal_error();
        }
    };

    if inv.status == InvoiceStatus::Draft {
        tx.rollback().await.ok();
        return plain_not_found();
    }
    if inv.status == InvoiceStatus::Void {
        tx.rollback().await.ok();
        return html_response(StatusCode::GONE, render_voided_page());
    }

    if !inv.reminders_paused {
        if let Err(err) = invoices::set_reminders_paused(&mut tx, inv.id, true, now).await {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, invoice_id = %inv.id, "failed pausing reminders");
            return plain_internal_error();
        }
        if let Err(err) = events::append(
            &mut tx,
            NewEvent {
                company_id: claims.company_id,
                kind: "reminders_paused_by_recipient",
                entity_id: Some(inv.id),
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({
                    "invoice_id": inv.id,
                    "invoice_number": inv.invoice_number,
                }),
                at: now,
            },
        )
        .await
        {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, invoice_id = %inv.id, "failed recording reminders_paused_by_recipient");
            return plain_internal_error();
        }
        if let Err(err) = tx.commit().await {
            tracing::error!(error = ?err, invoice_id = %inv.id, "failed committing public pause_reminders");
            return plain_internal_error();
        }
    } else {
        tx.rollback().await.ok();
    }

    let number = inv.invoice_number.as_deref().unwrap_or("Invoice");
    html_response(StatusCode::OK, render_reminders_paused_page(number))
}

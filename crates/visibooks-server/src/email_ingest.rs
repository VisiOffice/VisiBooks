//! Inbound email webhook (`POST /webhooks/books/email_ingest/{token}`) for the
//! Cloudflare email worker (#100).
//!
//! Order of handling:
//! 0. Disabled when no shared secret is configured on the server (`503`).
//! 1. Shared-secret header (`X-VisiBooks-Email-Secret`) compared in constant
//!    time (`401` otherwise).
//! 2. Digest reply token (`SEAM(#126)`): attachments refused with `422` so the
//!    worker sends the body; dispatches `digest_reply::receive(cx, envelope, body)`
//!    when resolved (answers `404` for unknown tokens until `#126` lands).
//! 3. Company inbox token lookup via `settings::company_for_inbox_token`
//!    (`404` if unknown/revoked).
//! 4. Steps 4–9: delegates to the system-actor command `inbox.ingest` inside a
//!    company-scoped RLS transaction.

use std::collections::HashMap;
use std::fmt;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use visibooks_domain::commands::{CommandSpec, RiskTier};
use visibooks_domain::email_ingest::{
    EMAIL_INGEST_SECRET_HEADER, MAX_DIGEST_HTML_CHARS, MAX_DIGEST_SUBJECT_CHARS, MAX_DIGEST_TEXT_CHARS,
    is_auto_submitted, is_digest_reply_token_shape, is_own_sending_domain, parse_dropped_attachments_param,
    parse_email_headers_param, parse_multipart_form_data, sanitize_dropped_attachments, sanitize_email_headers,
    truncate_chars, verify_shared_secret,
};
use visibooks_domain::permissions::Permission;
use visibooks_store::settings;

use crate::commands::{self, CommandError, Mode};
use crate::digest_reply::{self, DigestReplyBody, DigestReplyEnvelope};
use crate::{Actor, AppState};

/// Inbound Cloudflare email worker webhook path.
pub const EMAIL_INGEST_WEBHOOK_PATH: &str = "/webhooks/books/email_ingest/{token}";

/// Maximum HTTP request body size (32 MiB: accommodates a 20 MiB attachment
/// plus multipart framing or base64 JSON envelope overhead, allowing files over
/// 20 MiB to receive a clean 422 `"File must be under 20 MB"`).
pub const MAX_EMAIL_INGEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Server configuration for the inbound email ingest webhook.
///
/// The shared secret is redacted in `Debug` and never logged.
#[derive(Clone)]
pub struct EmailIngestConfig {
    secret: Vec<u8>,
    pub own_sending_domains: Vec<String>,
}

impl fmt::Debug for EmailIngestConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailIngestConfig")
            .field("secret", &"[REDACTED]")
            .field("own_sending_domains", &self.own_sending_domains)
            .finish()
    }
}

impl EmailIngestConfig {
    pub fn new(secret: impl AsRef<[u8]>, own_sending_domains: Vec<String>) -> anyhow::Result<Self> {
        let bytes = secret.as_ref();
        if bytes.is_empty() {
            anyhow::bail!("email ingest shared secret must not be empty");
        }
        let domains = own_sending_domains
            .into_iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        Ok(Self {
            secret: bytes.to_vec(),
            own_sending_domains: domains,
        })
    }

    pub fn verify_secret(&self, provided: Option<&str>) -> bool {
        verify_shared_secret(provided, &self.secret)
    }
}

struct ParsedWebhookFile {
    filename: Option<String>,
    content_type: Option<String>,
    bytes: Vec<u8>,
}

struct ParsedWebhookRequest {
    route_only: bool,
    email_from: Option<String>,
    email_subject: Option<String>,
    email_received_at: Option<DateTime<Utc>>,
    email_headers: Value,
    filename: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    dropped_attachments: Value,
    file: Option<ParsedWebhookFile>,
}

const DIGEST_REPLY_SPEC: CommandSpec = CommandSpec {
    name: "inbox.digest_reply",
    summary: "SEAM(#126): System-only handler invoking digest_reply::receive inside a command transaction.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Admin,
    input_schema: visibooks_domain::commands::NO_INPUT,
};

pub async fn handle_webhook(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // ── Step 0: Endpoint disabled when shared secret is unset ────────────────
    let Some(cfg) = state.email_ingest.as_ref() else {
        tracing::error!("email ingest webhook called while shared secret is not configured");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Email ingest webhook is not configured" })),
        )
            .into_response();
    };

    // ── Step 1: Constant-time shared-secret authentication ───────────────────
    let provided_secret = headers.get(EMAIL_INGEST_SECRET_HEADER).and_then(|v| v.to_str().ok());
    if !cfg.verify_secret(provided_secret) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Unauthorized" }))).into_response();
    }

    // Parse multipart/form-data, application/x-www-form-urlencoded, or application/json.
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parsed = match parse_webhook_payload(content_type, &body) {
        Ok(p) => p,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    };

    // ── Step 2: Daily digest reply token (SEAM(#126)) ────────────────────────
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed to begin unscoped tx for email ingest token lookup");
            return internal_error();
        }
    };

    let digest_company = match digest_reply::lookup_company(&mut tx, &token).await {
        Ok(c) => c,
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, "failed looking up digest reply token");
            return internal_error();
        }
    };

    if let Some(company_id) = digest_company {
        tx.rollback().await.ok();
        return handle_digest_reply(&state, cfg, company_id, &token, &parsed).await;
    }

    if is_digest_reply_token_shape(&token) {
        tx.rollback().await.ok();
        // Refuse attachments on digest reply tokens so the worker falls back to
        // sending the email body; until #126 lands, unknown digest tokens answer
        // with 404 just like any unknown inbox token.
        if !parsed.route_only && parsed.file.is_some() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "Digest replies are read from the body" })),
            )
                .into_response();
        }
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Unknown inbox token" }))).into_response();
    }

    // ── Step 3: Company inbox token lookup ───────────────────────────────────
    let company_id = match settings::company_for_inbox_token(&mut tx, &token).await {
        Ok(Some(cid)) => {
            tx.rollback().await.ok();
            cid
        }
        Ok(None) => {
            tx.rollback().await.ok();
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "Unknown inbox token" }))).into_response();
        }
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, "failed looking up inbox token");
            return internal_error();
        }
    };

    // ── Steps 4–9: Execute system-actor command `inbox.ingest` ───────────────
    let file_json = parsed.file.map(|f| {
        json!({
            "filename": f.filename,
            "content_type": f.content_type,
            "content_base64": BASE64_STANDARD.encode(&f.bytes),
        })
    });

    let cmd_input = json!({
        "route_only": parsed.route_only,
        "email_from": parsed.email_from,
        "email_subject": parsed.email_subject,
        "email_received_at": parsed.email_received_at,
        "email_headers": parsed.email_headers,
        "filename": parsed.filename,
        "html_body": parsed.html_body,
        "text_body": parsed.text_body,
        "dropped_attachments": parsed.dropped_attachments,
        "file": file_json,
    });

    match commands::run(
        &state,
        &Actor::System,
        company_id,
        "inbox.ingest",
        cmd_input,
        Mode::Commit { confirm_token: None },
    )
    .await
    {
        Ok(result) => {
            let status_u16 = result
                .get("http_status")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(200);
            let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::OK);
            let body = result.get("response").cloned().unwrap_or_else(|| json!({}));
            (status, Json(body)).into_response()
        }
        Err(CommandError::Refused {
            code: "payvy_inbound_address_missing",
            detail,
        }) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": detail }))).into_response(),
        Err(CommandError::Refused { detail, .. } | CommandError::RefusedWith { detail, .. }) => {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": detail }))).into_response()
        }
        Err(CommandError::Invalid(detail)) => {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": detail }))).into_response()
        }
        Err(err) => {
            tracing::error!(error = ?err, company_id = %company_id, "inbox.ingest failed");
            internal_error()
        }
    }
}

async fn handle_digest_reply(
    state: &AppState,
    cfg: &EmailIngestConfig,
    company_id: uuid::Uuid,
    token: &str,
    parsed: &ParsedWebhookRequest,
) -> Response {
    if parsed.route_only {
        return (StatusCode::OK, Json(json!({ "route": "visibooks" }))).into_response();
    }
    if is_auto_submitted(&parsed.email_headers)
        || is_own_sending_domain(parsed.email_from.as_deref(), &cfg.own_sending_domains)
    {
        return (
            StatusCode::OK,
            Json(json!({ "status": "ignored", "reason": "automatic" })),
        )
            .into_response();
    }
    if parsed.file.is_some() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "Digest replies are read from the body" })),
        )
            .into_response();
    }

    let envelope = DigestReplyEnvelope {
        token: token.to_owned(),
        from: parsed.email_from.clone().unwrap_or_default(),
        header_from: parsed
            .email_headers
            .get("header_from")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sender_auth: parsed
            .email_headers
            .get("arc_authentication_results")
            .and_then(Value::as_str)
            .map(str::to_owned),
        subject: parsed
            .email_subject
            .as_deref()
            .map(|s| truncate_chars(s, MAX_DIGEST_SUBJECT_CHARS)),
        auto_submitted: false,
        received_at: parsed.email_received_at,
    };
    let reply_body = DigestReplyBody {
        text_body: truncate_chars(parsed.text_body.as_deref().unwrap_or(""), MAX_DIGEST_TEXT_CHARS),
        html_body: truncate_chars(parsed.html_body.as_deref().unwrap_or(""), MAX_DIGEST_HTML_CHARS),
    };

    // SEAM(#126): delegate to `digest_reply::receive(cx, envelope, body)` inside a
    // system command transaction.
    let res = commands::run_spec(
        state,
        &Actor::System,
        company_id,
        &DIGEST_REPLY_SPEC,
        json!({}),
        Mode::Commit { confirm_token: None },
        move |cx, _input| {
            Box::pin(async move {
                let outcome = digest_reply::receive(cx, &envelope, &reply_body).await?;
                Ok(json!({ "accepted": outcome.accepted }))
            })
        },
    )
    .await;

    match res {
        Ok(_) => (
            StatusCode::ACCEPTED,
            Json(json!({ "status": "accepted", "kind": "digest_reply" })),
        )
            .into_response(),
        Err(CommandError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, Json(json!({ "error": "Unknown inbox token" }))).into_response()
        }
        Err(CommandError::Refused { detail, .. } | CommandError::Invalid(detail)) => {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": detail }))).into_response()
        }
        Err(err) => {
            tracing::error!(error = ?err, "digest reply handler failed");
            internal_error()
        }
    }
}

fn parse_webhook_payload(content_type: &str, body: &[u8]) -> Result<ParsedWebhookRequest, String> {
    let media_type = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();

    if media_type == "multipart/form-data" {
        let mp = parse_multipart_form_data(content_type, body).map_err(|e| e.to_string())?;
        return Ok(ParsedWebhookRequest {
            route_only: parse_bool_field(mp.field("route_only")),
            email_from: non_empty_field(mp.field("email_from")),
            email_subject: non_empty_field(mp.field("email_subject")),
            email_received_at: parse_timestamp_field(mp.field("email_received_at")),
            email_headers: parse_email_headers_param(mp.field("email_headers")),
            filename: non_empty_field(mp.field("filename")),
            html_body: non_empty_field(mp.field("html_body")),
            text_body: non_empty_field(mp.field("text_body")),
            dropped_attachments: parse_dropped_attachments_param(mp.field("dropped_attachments")),
            file: mp.file.map(|f| ParsedWebhookFile {
                filename: f.filename,
                content_type: f.content_type,
                bytes: f.bytes,
            }),
        });
    }

    if media_type == "application/json" {
        let val: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON body: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "JSON body must be an object".to_owned())?;
        let route_only = match obj.get("route_only") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => parse_bool_field(Some(s)),
            _ => false,
        };
        let email_headers = match obj.get("email_headers") {
            Some(Value::String(s)) => parse_email_headers_param(Some(s)),
            Some(v) => sanitize_email_headers(v),
            None => json!({}),
        };
        let dropped_attachments = match obj.get("dropped_attachments") {
            Some(Value::String(s)) => parse_dropped_attachments_param(Some(s)),
            Some(v) => sanitize_dropped_attachments(v),
            None => json!([]),
        };
        let file = match obj.get("file") {
            None | Some(Value::Null) => None,
            Some(Value::Object(fobj)) => {
                let b64 = fobj
                    .get("content_base64")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "file.content_base64 is required".to_owned())?;
                let bytes = BASE64_STANDARD
                    .decode(b64)
                    .map_err(|_| "file.content_base64 is not valid base64".to_owned())?;
                Some(ParsedWebhookFile {
                    filename: fobj.get("filename").and_then(Value::as_str).map(str::to_owned),
                    content_type: fobj.get("content_type").and_then(Value::as_str).map(str::to_owned),
                    bytes,
                })
            }
            _ => return Err("file must be an object".to_owned()),
        };

        return Ok(ParsedWebhookRequest {
            route_only,
            email_from: json_str_field(obj, "email_from"),
            email_subject: json_str_field(obj, "email_subject"),
            email_received_at: parse_timestamp_field(obj.get("email_received_at").and_then(Value::as_str)),
            email_headers,
            filename: json_str_field(obj, "filename"),
            html_body: json_str_field(obj, "html_body"),
            text_body: json_str_field(obj, "text_body"),
            dropped_attachments,
            file,
        });
    }

    // Default / `application/x-www-form-urlencoded` (or empty body).
    if body.is_empty() || media_type.is_empty() || media_type == "application/x-www-form-urlencoded" {
        let mut fields: HashMap<String, String> = HashMap::new();
        for (k, v) in url::form_urlencoded::parse(body) {
            fields.insert(k.into_owned(), v.into_owned());
        }
        let get = |k: &str| fields.get(k).map(String::as_str);
        return Ok(ParsedWebhookRequest {
            route_only: parse_bool_field(get("route_only")),
            email_from: non_empty_field(get("email_from")),
            email_subject: non_empty_field(get("email_subject")),
            email_received_at: parse_timestamp_field(get("email_received_at")),
            email_headers: parse_email_headers_param(get("email_headers")),
            filename: non_empty_field(get("filename")),
            html_body: non_empty_field(get("html_body")),
            text_body: non_empty_field(get("text_body")),
            dropped_attachments: parse_dropped_attachments_param(get("dropped_attachments")),
            file: None,
        });
    }

    Err(format!("unsupported Content-Type: {media_type}"))
}

fn parse_bool_field(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("true") || s == "1")
}

fn non_empty_field(raw: Option<&str>) -> Option<String> {
    raw.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn json_str_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_timestamp_field(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "Internal error" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_form_urlencoded_and_json_payloads() {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        ser.append_pair("route_only", "true")
            .append_pair("email_from", "Metro Billing <billing@metrodumpster.example>");
        let encoded = ser.finish();
        let parsed = parse_webhook_payload("application/x-www-form-urlencoded", encoded.as_bytes()).unwrap();
        assert!(parsed.route_only);
        assert_eq!(
            parsed.email_from.as_deref(),
            Some("Metro Billing <billing@metrodumpster.example>")
        );

        let json_body = serde_json::to_vec(&json!({
            "route_only": true,
            "email_from": "vendor@northwind.example",
            "email_headers": { "message_id": "<j1@northwind.example>" }
        }))
        .unwrap();
        let parsed_json = parse_webhook_payload("application/json; charset=utf-8", &json_body).unwrap();
        assert!(parsed_json.route_only);
        assert_eq!(parsed_json.email_from.as_deref(), Some("vendor@northwind.example"));
        assert_eq!(parsed_json.email_headers["message_id"], "<j1@northwind.example>");
    }
}

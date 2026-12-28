//! HTTP resilience middleware: per-request IDs (echoed in response headers and
//! attached to tracing spans) and configurable request timeouts with a separate
//! limit for long-running endpoints.

use std::time::Duration;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tracing::Instrument;

/// Response and optional incoming request header carrying the per-request ID.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Maximum accepted length of a caller-supplied `x-request-id` header.
const MAX_REQUEST_ID_LEN: usize = 128;

/// Default HTTP request timeout for ordinary endpoints (60 seconds).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Default HTTP request timeout for long-running endpoints such as ledger
/// exports, CSV imports, and multi-entity consolidations (300 seconds).
pub const DEFAULT_LONG_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Per-request identifier stored in Axum request extensions and echoed on the
/// `x-request-id` response header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(pub String);

/// Configurable HTTP request timeouts for ordinary vs. long-running endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    /// Timeout for ordinary HTTP endpoints. `None` disables the timeout.
    pub default: Option<Duration>,
    /// Timeout for long-running endpoints (ledger export, CSV import, email
    /// ingest, consolidation, general ledger, invariant checks, MCP). `None`
    /// exempts them from the HTTP timeout.
    pub long_running: Option<Duration>,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            default: Some(DEFAULT_REQUEST_TIMEOUT),
            long_running: Some(DEFAULT_LONG_REQUEST_TIMEOUT),
        }
    }
}

/// Validates a caller-supplied `x-request-id` header value or generates a fresh
/// UUIDv7 when absent or malformed.
pub fn resolve_request_id(headers: &HeaderMap) -> String {
    if let Some(raw) = headers.get(REQUEST_ID_HEADER).and_then(|v| v.to_str().ok()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= MAX_REQUEST_ID_LEN
            && trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return trimmed.to_owned();
        }
    }
    visibooks_store::new_id().to_string()
}

/// Returns `true` for endpoints expected to legitimately exceed the default
/// HTTP request timeout (exports, imports, multi-entity consolidation, bulk
/// invariant checks, email ingest rendering, and MCP tool dispatch).
pub fn is_long_running_path(path: &str) -> bool {
    if path == "/mcp" || path.starts_with("/webhooks/books/email_ingest/") {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/companies/")
        && let Some((_, cmd)) = rest.split_once("/commands/")
    {
        return matches!(
            cmd,
            "ledger_export.create"
                | "csv_import.preview"
                | "csv_import.confirm"
                | "feed_csv_upload.preview"
                | "feed_csv_upload.confirm"
                | "report.consolidation"
                | "report.general_ledger"
                | "ledger.check_invariants"
                | "automation.run_post_import"
                | "automation.run_nightly"
                | "automation.run"
        );
    }
    false
}

/// Resolves the effective HTTP timeout for `path`, treating zero durations as
/// disabled (`None`).
pub fn timeout_for_path(timeouts: HttpTimeouts, path: &str) -> Option<Duration> {
    let selected = if is_long_running_path(path) {
        timeouts.long_running
    } else {
        timeouts.default
    };
    selected.filter(|d| !d.is_zero())
}

/// Middleware that assigns (or preserves) an `x-request-id`, attaches a
/// `tracing` span tagged with `request_id`, `method`, and `path` for the
/// lifetime of the request, and echoes `x-request-id` on the response.
pub async fn request_id_middleware(mut req: Request, next: Next) -> Response {
    let request_id = resolve_request_id(req.headers());
    req.extensions_mut().insert(RequestId(request_id.clone()));

    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let span = tracing::info_span!(
        "http_request",
        request_id = %request_id,
        method = %method,
        path = %path,
    );

    let mut resp = next.run(req).instrument(span).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    resp
}

/// Middleware enforcing [`HttpTimeouts`] per request path, returning HTTP 504
/// Gateway Timeout with a stable JSON error envelope when exceeded.
pub async fn request_timeout_middleware(State(timeouts): State<HttpTimeouts>, req: Request, next: Next) -> Response {
    let Some(limit) = timeout_for_path(timeouts, req.uri().path()) else {
        return next.run(req).await;
    };

    match tokio::time::timeout(limit, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => {
            tracing::warn!(
                timeout_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
                "http request timed out"
            );
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({
                    "error": {
                        "code": "request_timeout",
                        "message": "request timed out",
                    }
                })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_request_id_preserves_valid_and_replaces_invalid() {
        let mut headers = HeaderMap::new();
        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("req-abc_123.45"));
        assert_eq!(resolve_request_id(&headers), "req-abc_123.45");

        // Empty, whitespace, control characters, or overly long values are replaced.
        let mut empty = HeaderMap::new();
        empty.insert(REQUEST_ID_HEADER, HeaderValue::from_static("   "));
        let generated = resolve_request_id(&empty);
        assert!(uuid::Uuid::parse_str(&generated).is_ok());

        let mut spaces = HeaderMap::new();
        spaces.insert(REQUEST_ID_HEADER, HeaderValue::from_static("bad id with spaces"));
        let generated2 = resolve_request_id(&spaces);
        assert!(uuid::Uuid::parse_str(&generated2).is_ok());

        let mut too_long = HeaderMap::new();
        let long_val = "a".repeat(MAX_REQUEST_ID_LEN + 1);
        too_long.insert(REQUEST_ID_HEADER, HeaderValue::from_str(&long_val).unwrap());
        let generated3 = resolve_request_id(&too_long);
        assert!(uuid::Uuid::parse_str(&generated3).is_ok());
    }

    #[test]
    fn timeout_routing_separates_default_and_long_running_endpoints() {
        let timeouts = HttpTimeouts {
            default: Some(Duration::from_secs(60)),
            long_running: Some(Duration::from_secs(300)),
        };

        assert!(!is_long_running_path("/health"));
        assert!(!is_long_running_path("/api/companies/123/commands/journal.list"));
        assert!(!is_long_running_path(
            "/api/companies/123/commands/report.trial_balance"
        ));
        assert_eq!(
            timeout_for_path(timeouts, "/api/companies/123/commands/journal.list"),
            Some(Duration::from_secs(60))
        );

        assert!(is_long_running_path("/api/companies/123/commands/ledger_export.create"));
        assert!(is_long_running_path("/api/companies/123/commands/csv_import.confirm"));
        assert!(is_long_running_path("/api/companies/123/commands/report.consolidation"));
        assert!(is_long_running_path("/webhooks/books/email_ingest/tok123"));
        assert!(is_long_running_path("/mcp"));
        assert_eq!(
            timeout_for_path(timeouts, "/api/companies/123/commands/ledger_export.create"),
            Some(Duration::from_secs(300))
        );

        // Exempting long-running endpoints (None) leaves default intact.
        let exempt = HttpTimeouts {
            default: Some(Duration::from_secs(30)),
            long_running: None,
        };
        assert_eq!(
            timeout_for_path(exempt, "/api/companies/123/commands/ledger_export.create"),
            None
        );
        assert_eq!(
            timeout_for_path(exempt, "/api/companies/123/commands/journal.list"),
            Some(Duration::from_secs(30))
        );
    }
}

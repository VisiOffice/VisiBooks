//! Pure outbound webhook rules: fixed books event catalogue, URL and SSRF
//! validation, HMAC-SHA256 signing/verification, receiver deduplication
//! detection, retry backoff, echo guard, and payload builders.
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use chrono::{DateTime, NaiveDate, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use url::{Host, Url};
use uuid::Uuid;

use crate::Cents;
use crate::payment::{PaymentMethod, should_emit_webhook_for_source};

type HmacSha256 = Hmac<Sha256>;

/// Number of consecutive delivery failures before an endpoint is auto-disabled.
pub const CONSECUTIVE_FAILURE_THRESHOLD: i32 = 10;

/// Total attempts per delivery: 1 initial attempt + 3 retries with growing backoff.
pub const DEFAULT_MAX_ATTEMPTS: i32 = 4;

/// HTTP timeout for outbound webhook deliveries (seconds).
pub const HTTP_TIMEOUT_SECS: u64 = 10;

/// Maximum stored characters for receiver response bodies.
pub const MAX_RESPONSE_BODY_CHARS: usize = 2_000;

/// Maximum stored characters for delivery error messages.
pub const MAX_ERROR_MESSAGE_CHARS: usize = 500;

/// Maximum length of an endpoint URL.
pub const MAX_URL_CHARS: usize = 2_048;

/// Maximum length of an endpoint description.
pub const MAX_DESCRIPTION_CHARS: usize = 500;

/// Maximum length of an endpoint `owner_source` identifier (echo guard).
pub const MAX_OWNER_SOURCE_CHARS: usize = 100;

/// Header carrying the HMAC-SHA256 signature (`sha256=<hex>`).
pub const HEADER_SIGNATURE: &str = "X-VisiBooks-Signature";

/// Header carrying the Unix timestamp (seconds) included in the signed string.
pub const HEADER_TIMESTAMP: &str = "X-VisiBooks-Timestamp";

/// Header carrying the books event type (e.g. `books.payment.applied`).
pub const HEADER_EVENT: &str = "X-VisiBooks-Event";

/// Header carrying the delivery UUID.
pub const HEADER_DELIVERY: &str = "X-VisiBooks-Delivery";

/// User-Agent sent on outbound webhook HTTP requests.
pub const WEBHOOK_USER_AGENT: &str = "VisiBooks-Webhooks/1.0";

/// Fixed catalogue of supported books outbound webhook events.
pub const SUPPORTED_WEBHOOK_EVENTS: &[&str] = &[
    "books.contact.created",
    "books.invoice.created",
    "books.invoice.posted",
    "books.invoice.voided",
    "books.invoice.paid",
    "books.payment.created",
    "books.payment.applied",
    "books.payment.voided",
    "books.payment.refunded",
    "books.bill.created",
    "books.bill.posted",
    "books.bill.voided",
    "books.bill.paid",
    "books.vendor_payment.created",
    "books.vendor_payment.applied",
    "books.vendor_payment.voided",
    "books.period.closed",
    "books.period.reopened",
    "books.reconciliation.completed",
    "books.reconciliation.invalidated",
];

/// Returns whether `event_type` is in the fixed books webhook event catalogue.
pub fn is_supported_event(event_type: &str) -> bool {
    SUPPORTED_WEBHOOK_EVENTS.contains(&event_type)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEndpointStatus {
    Active,
    Paused,
    Disabled,
}

impl WebhookEndpointStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            WebhookEndpointStatus::Active => "active",
            WebhookEndpointStatus::Paused => "paused",
            WebhookEndpointStatus::Disabled => "disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => Self::Active,
            "paused" => Self::Paused,
            "disabled" => Self::Disabled,
            _ => return None,
        })
    }
}

impl fmt::Display for WebhookEndpointStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookDeliveryStatus {
    Pending,
    Sending,
    Success,
    Failed,
    Deduplicated,
    Suppressed,
}

impl WebhookDeliveryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            WebhookDeliveryStatus::Pending => "pending",
            WebhookDeliveryStatus::Sending => "sending",
            WebhookDeliveryStatus::Success => "success",
            WebhookDeliveryStatus::Failed => "failed",
            WebhookDeliveryStatus::Deduplicated => "deduplicated",
            WebhookDeliveryStatus::Suppressed => "suppressed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "sending" => Self::Sending,
            "success" => Self::Success,
            "failed" => Self::Failed,
            "deduplicated" => Self::Deduplicated,
            "suppressed" => Self::Suppressed,
            _ => return None,
        })
    }

    /// True once a receiver has acknowledged the delivery (`success` or
    /// `deduplicated`) or it was permanently suppressed.
    pub const fn is_terminal_ack_or_suppressed(self) -> bool {
        matches!(self, Self::Success | Self::Deduplicated | Self::Suppressed)
    }
}

impl fmt::Display for WebhookDeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookValidationError {
    #[error("url is required")]
    EmptyUrl,
    #[error("url must be at most {MAX_URL_CHARS} characters")]
    UrlTooLong,
    #[error("url is not a valid URL: {0}")]
    InvalidUrl(String),
    #[error("url must use https")]
    HttpsRequired,
    #[error("url must not contain embedded credentials")]
    CredentialsNotAllowed,
    #[error("url must include a host")]
    MissingHost,
    #[error("url target is a forbidden private, loopback, or link-local address ({0})")]
    ForbiddenAddress(String),
    #[error("events must contain at least one event")]
    EmptyEvents,
    #[error("unsupported webhook events: {0}")]
    UnsupportedEvents(String),
    #[error("{field} must be at most {max} characters")]
    FieldTooLong { field: &'static str, max: usize },
}

impl WebhookValidationError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ForbiddenAddress(_) => "webhook_url_forbidden",
            Self::HttpsRequired => "webhook_url_https_required",
            Self::UnsupportedEvents(_) => "unsupported_webhook_events",
            Self::EmptyEvents => "empty_webhook_events",
            _ => "invalid_webhook_input",
        }
    }
}

/// Validates and normalizes a webhook endpoint URL.
///
/// Outside test configurations (`allow_http = false`), only `https://` URLs are
/// permitted. Embedded credentials, forbidden local hostnames, and private,
/// loopback, link-local, CGNAT, multicast, broadcast, unspecified, or reserved
/// IP literals are always refused.
pub fn validate_endpoint_url(raw: &str, allow_http: bool) -> Result<String, WebhookValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WebhookValidationError::EmptyUrl);
    }
    if trimmed.chars().count() > MAX_URL_CHARS {
        return Err(WebhookValidationError::UrlTooLong);
    }

    let parsed = Url::parse(trimmed).map_err(|e| WebhookValidationError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_http => {}
        "http" => return Err(WebhookValidationError::HttpsRequired),
        other => {
            return Err(WebhookValidationError::InvalidUrl(format!(
                "unsupported scheme '{other}'"
            )));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(WebhookValidationError::CredentialsNotAllowed);
    }

    let host = parsed.host().ok_or(WebhookValidationError::MissingHost)?;
    match host {
        Host::Ipv4(v4) => {
            if is_forbidden_ip(IpAddr::V4(v4)) {
                return Err(WebhookValidationError::ForbiddenAddress(v4.to_string()));
            }
        }
        Host::Ipv6(v6) => {
            if is_forbidden_ip(IpAddr::V6(v6)) {
                return Err(WebhookValidationError::ForbiddenAddress(v6.to_string()));
            }
        }
        Host::Domain(domain) => {
            if is_forbidden_hostname(domain) {
                return Err(WebhookValidationError::ForbiddenAddress(domain.to_owned()));
            }
        }
    }

    Ok(parsed.to_string())
}

/// Returns `true` if `host` is a local/internal hostname that must never be
/// targeted by outbound webhooks.
pub fn is_forbidden_hostname(host: &str) -> bool {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized == "metadata.google.internal"
    {
        return true;
    }
    // Catch dotted-quad / numeric forms if ever passed as a domain string.
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return is_forbidden_ip(ip);
    }
    false
}

/// Returns `true` if `ip` is private, loopback, link-local, CGNAT, unspecified,
/// multicast, broadcast, or otherwise non-globally-routable (SSRF defense).
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_loopback()          // 127.0.0.0/8
        || v4.is_private()    // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local() // 169.254.0.0/16 (incl. cloud metadata 169.254.169.254)
        || v4.is_unspecified()// 0.0.0.0
        || a == 0             // 0.0.0.0/8 ("this network")
        || v4.is_broadcast()  // 255.255.255.255
        || v4.is_multicast()  // 224.0.0.0/4
        || (a == 100 && (b & 0b1100_0000) == 64) // 100.64.0.0/10 (RFC 6598 CGNAT)
        || (a == 198 && (b == 18 || b == 19))    // 198.18.0.0/15 (benchmarking)
        || a >= 240 // 240.0.0.0/4 (reserved)
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback()           // ::1
        || v6.is_unspecified()    // ::
        || v6.is_multicast()      // ff00::/8
        || v6.is_unique_local()   // fc00::/7
        || v6.is_unicast_link_local()
    // fe80::/10
    {
        return true;
    }

    // IPv4-mapped IPv6 (`::ffff:a.b.c.d`): check the underlying IPv4 address.
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }

    let segs = v6.segments();

    // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`).
    if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(v4);
    }

    // Deprecated site-local (`fec0::/10`).
    if (segs[0] & 0xffc0) == 0xfec0 {
        return true;
    }

    // 6to4 (`2002::/16`) embeds an IPv4 address in segments 1..=2.
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_forbidden_ipv4(v4);
    }

    // Teredo (`2001:0000::/32`).
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        return true;
    }

    // Discard prefix (`100::/64`).
    if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 {
        return true;
    }

    false
}

/// Validates that `events` is non-empty and every entry is in the fixed
/// [`SUPPORTED_WEBHOOK_EVENTS`] catalogue, deduplicating while preserving order.
pub fn validate_subscribed_events(events: &[String]) -> Result<Vec<String>, WebhookValidationError> {
    if events.is_empty() {
        return Err(WebhookValidationError::EmptyEvents);
    }
    let mut unsupported = Vec::new();
    let mut deduped = Vec::with_capacity(events.len());
    let mut seen = HashSet::with_capacity(events.len());
    for raw in events {
        let trimmed = raw.trim();
        if !is_supported_event(trimmed) {
            if !unsupported.iter().any(|u: &String| u == trimmed) {
                unsupported.push(trimmed.to_owned());
            }
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            deduped.push(trimmed.to_owned());
        }
    }
    if !unsupported.is_empty() {
        return Err(WebhookValidationError::UnsupportedEvents(unsupported.join(", ")));
    }
    if deduped.is_empty() {
        return Err(WebhookValidationError::EmptyEvents);
    }
    Ok(deduped)
}

pub fn normalize_optional_description(raw: Option<&str>) -> Result<Option<String>, WebhookValidationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(WebhookValidationError::FieldTooLong {
            field: "description",
            max: MAX_DESCRIPTION_CHARS,
        });
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn normalize_optional_owner_source(raw: Option<&str>) -> Result<Option<String>, WebhookValidationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_OWNER_SOURCE_CHARS {
        return Err(WebhookValidationError::FieldTooLong {
            field: "owner_source",
            max: MAX_OWNER_SOURCE_CHARS,
        });
    }
    Ok(Some(trimmed.to_ascii_lowercase()))
}

/// Echo guard: returns `false` when the event originated from the same system
/// that owns this endpoint (case-insensitive), preventing echo loops.
pub fn should_deliver_to_endpoint(originated_from: Option<&str>, endpoint_owner_source: Option<&str>) -> bool {
    let Some(owner_source) = endpoint_owner_source else {
        return true;
    };
    should_emit_webhook_for_source(originated_from, owner_source)
}

/// Computes `X-VisiBooks-Signature` (`sha256=<hex>`) over `"{timestamp}.{body}"`.
pub fn sign_outbound_webhook(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let ts = timestamp.to_string();
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(ts.as_bytes());
    mac.update(b".");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(tag))
}

/// Constant-time verification of an outbound `X-VisiBooks-Signature` header
/// against `secret`, `timestamp`, and the exact raw `body` bytes.
pub fn verify_outbound_webhook(secret: &[u8], timestamp: i64, signature_header: &str, body: &[u8]) -> bool {
    let Some(hex_tag) = signature_header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Ok(provided) = hex::decode(hex_tag) else {
        return false;
    };
    if provided.len() != 32 {
        return false;
    }
    let ts = timestamp.to_string();
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(ts.as_bytes());
    mac.update(b".");
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    bool::from(expected.as_slice().ct_eq(provided.as_slice()))
}

/// Detects receiver-side deduplication signaled by a 2xx JSON object body
/// containing `"duplicate": true`.
///
/// Unparseable, non-object, or empty bodies return `false` so genuine 2xx
/// responses such as `"OK"` or `""` are recorded as `success`.
pub fn is_receiver_deduplicated(response_body: &str) -> bool {
    let trimmed = response_body.trim();
    if trimmed.is_empty() {
        return false;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => map.get("duplicate") == Some(&Value::Bool(true)),
        _ => false,
    }
}

/// Growing retry backoff in seconds after `failed_attempt` (1-indexed).
///
/// With `DEFAULT_MAX_ATTEMPTS = 4` (1 initial attempt + 3 retries):
/// - after attempt 1 fails -> 15 seconds
/// - after attempt 2 fails -> 60 seconds
/// - after attempt 3 fails -> 300 seconds
pub fn retry_backoff_seconds(failed_attempt: i32) -> i64 {
    match failed_attempt {
        i32::MIN..=1 => 15,
        2 => 60,
        3 => 300,
        _ => 900,
    }
}

pub fn truncate_response_body(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    Some(truncate_chars(raw, MAX_RESPONSE_BODY_CHARS))
}

pub fn truncate_error_message(raw: &str) -> String {
    truncate_chars(raw.trim(), MAX_ERROR_MESSAGE_CHARS)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        s.chars().take(max).collect()
    }
}

/// Builds the canonical outbound webhook envelope JSON once per event:
/// `{"event": ..., "event_id": ..., "occurred_at": ..., "data": ...}`.
pub fn build_webhook_envelope(event: &str, event_id: &str, occurred_at: DateTime<Utc>, data: Value) -> String {
    serde_json::to_string(&json!({
        "event": event,
        "event_id": event_id,
        "occurred_at": occurred_at.to_rfc3339(),
        "data": data,
    }))
    .expect("serializing webhook envelope never fails")
}

// ── Receivables & books payload builders ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentAppliedWebhookItem {
    pub invoice_id: Uuid,
    pub invoice_external_id: Option<String>,
    pub invoice_number: Option<String>,
    pub amount_cents: Cents,
}

#[derive(Debug, Clone)]
pub struct PaymentAppliedWebhookInput<'a> {
    pub payment_id: Uuid,
    pub external_id: Option<&'a str>,
    pub contact_id: Uuid,
    pub contact_external_id: Option<&'a str>,
    pub paid_on: NaiveDate,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: PaymentMethod,
    pub reference: Option<&'a str>,
    pub applications: Vec<PaymentAppliedWebhookItem>,
}

/// Builds the `books.payment.applied` `data` object matching Rails
/// `Books::Payments::Webhooks.applied_payload`.
pub fn build_payment_applied_data(input: PaymentAppliedWebhookInput<'_>) -> Value {
    let applications: Vec<Value> = input
        .applications
        .into_iter()
        .map(|a| {
            json!({
                "invoice_id": a.invoice_id,
                "invoice_external_id": a.invoice_external_id,
                "invoice_number": a.invoice_number,
                "amount_cents": a.amount_cents,
            })
        })
        .collect();

    json!({
        "payment_id": input.payment_id,
        "external_id": input.external_id,
        "source": "visibooks",
        "contact_id": input.contact_id,
        "contact_external_id": input.contact_external_id,
        "paid_on": input.paid_on.to_string(),
        "amount_cents": input.amount_cents,
        "currency": input.currency,
        "method": input.method,
        "reference": input.reference,
        "applications": applications,
    })
}

/// Builds the `books.payment.voided` `data` object matching Rails
/// `Books::Payments::Webhooks.voided`.
pub fn build_payment_voided_data(payment_id: Uuid, external_id: Option<&str>, reason: &str) -> Value {
    json!({
        "payment_id": payment_id,
        "external_id": external_id,
        "reason": reason,
        "source": "visibooks",
    })
}

/// Builds the `books.payment.refunded` `data` object matching Rails
/// `Books::Payments::Refund#fire_webhook!`.
pub fn build_payment_refunded_data(
    payment_id: Uuid,
    refund_amount_cents: Cents,
    credit_note_id: Option<Uuid>,
    invoice_ids: &[Uuid],
    full_refund: bool,
) -> Value {
    json!({
        "payment_id": payment_id,
        "refund_amount_cents": refund_amount_cents,
        "credit_note_id": credit_note_id,
        "invoice_ids": invoice_ids,
        "full_refund": full_refund,
    })
}

/// Builds the `books.contact.created` `data` object.
pub fn build_contact_created_data(contact_id: Uuid, external_id: Option<&str>, external_source: Option<&str>) -> Value {
    let mut map = Map::new();
    map.insert("contact_id".to_owned(), json!(contact_id));
    map.insert("external_id".to_owned(), json!(external_id));
    if let Some(src) = external_source {
        map.insert("external_source".to_owned(), json!(src));
    }
    Value::Object(map)
}

/// Builds the `books.invoice.created` `data` object.
pub fn build_invoice_created_data(invoice_id: Uuid, external_id: Option<&str>) -> Value {
    json!({
        "invoice_id": invoice_id,
        "external_id": external_id,
    })
}

/// Builds `books.invoice.posted`, `books.invoice.voided`, or `books.invoice.paid` `data`.
pub fn build_invoice_lifecycle_data(
    invoice_id: Uuid,
    external_id: Option<&str>,
    invoice_number: Option<&str>,
) -> Value {
    json!({
        "invoice_id": invoice_id,
        "external_id": external_id,
        "invoice_number": invoice_number,
    })
}

/// Builds the `books.payment.created` `data` object.
pub fn build_payment_created_data(payment_id: Uuid, external_id: Option<&str>) -> Value {
    json!({
        "payment_id": payment_id,
        "external_id": external_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn url_validation_enforces_https_and_blocks_ssrf_targets() {
        assert_eq!(
            validate_endpoint_url("https://hooks.example.test/books", false).unwrap(),
            "https://hooks.example.test/books"
        );
        assert_eq!(
            validate_endpoint_url("http://hooks.example.test/books", false).unwrap_err(),
            WebhookValidationError::HttpsRequired
        );
        assert_eq!(
            validate_endpoint_url("http://hooks.example.test/books", true).unwrap(),
            "http://hooks.example.test/books"
        );

        let forbidden_urls = [
            "https://localhost/hook",
            "https://api.localhost/hook",
            "https://service.local/hook",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://127.0.0.1/hook",
            "https://127.1.2.3/hook",
            "https://10.0.0.1/hook",
            "https://172.16.0.1/hook",
            "https://172.31.255.254/hook",
            "https://192.168.1.1/hook",
            "https://169.254.169.254/latest/meta-data/",
            "https://100.64.0.1/hook",
            "https://0.0.0.0/hook",
            "https://224.0.0.1/hook",
            "https://240.0.0.1/hook",
            "https://[::1]/hook",
            "https://[::]/hook",
            "https://[fc00::1]/hook",
            "https://[fd12:3456::1]/hook",
            "https://[fe80::1]/hook",
            "https://[::ffff:127.0.0.1]/hook",
            "https://[::ffff:169.254.169.254]/hook",
            "https://[::ffff:10.0.0.5]/hook",
            "https://[2002:7f00:0001::1]/hook",
        ];
        for bad in forbidden_urls {
            assert!(
                matches!(
                    validate_endpoint_url(bad, true),
                    Err(WebhookValidationError::ForbiddenAddress(_))
                ),
                "expected {bad} to be refused as forbidden"
            );
        }

        // Public IPv4 and IPv6 literals are allowed when HTTPS.
        assert!(validate_endpoint_url("https://93.184.216.34/hook", false).is_ok());
        assert!(validate_endpoint_url("https://[2606:2800:220:1:248:1893:25c8:1946]/hook", false).is_ok());

        // Embedded credentials and non-HTTP schemes are refused.
        assert_eq!(
            validate_endpoint_url("https://user:pass@hooks.example.test/hook", false).unwrap_err(),
            WebhookValidationError::CredentialsNotAllowed
        );
        assert!(matches!(
            validate_endpoint_url("ftp://hooks.example.test/hook", true),
            Err(WebhookValidationError::InvalidUrl(_))
        ));
    }

    #[test]
    fn event_validation_dedupes_and_rejects_unknown_or_empty() {
        assert_eq!(
            validate_subscribed_events(&[]).unwrap_err(),
            WebhookValidationError::EmptyEvents
        );
        assert_eq!(
            validate_subscribed_events(&[
                "books.payment.applied".into(),
                "books.payment.applied".into(),
                "books.invoice.paid".into(),
            ])
            .unwrap(),
            vec!["books.payment.applied".to_owned(), "books.invoice.paid".to_owned()]
        );
        assert!(matches!(
            validate_subscribed_events(&["books.payment.applied".into(), "books.unknown.event".into()]),
            Err(WebhookValidationError::UnsupportedEvents(s)) if s == "books.unknown.event"
        ));
    }

    #[test]
    fn receiver_deduplication_detection_matches_spec() {
        assert!(is_receiver_deduplicated(
            r#"{"status":"ok","duplicate":true,"event_id":null}"#
        ));
        assert!(!is_receiver_deduplicated(
            r#"{"status":"ok","duplicate":false,"event_id":"5626d5af"}"#
        ));
        assert!(!is_receiver_deduplicated(r#"{"duplicate":"true"}"#));
        assert!(!is_receiver_deduplicated("OK"));
        assert!(!is_receiver_deduplicated(""));
        assert!(!is_receiver_deduplicated("   "));
        assert!(!is_receiver_deduplicated("[true]"));
    }

    #[test]
    fn echo_guard_skips_only_matching_owner_source() {
        assert!(!should_deliver_to_endpoint(Some("partner_crm"), Some("partner_crm")));
        assert!(!should_deliver_to_endpoint(Some("Partner_CRM"), Some("partner_crm")));
        assert!(should_deliver_to_endpoint(Some("partner_crm"), Some("analytics")));
        assert!(should_deliver_to_endpoint(Some("partner_crm"), None));
        assert!(should_deliver_to_endpoint(None, Some("partner_crm")));
        assert!(should_deliver_to_endpoint(None, None));
    }

    #[test]
    fn retry_backoff_is_strictly_growing() {
        let b1 = retry_backoff_seconds(1);
        let b2 = retry_backoff_seconds(2);
        let b3 = retry_backoff_seconds(3);
        assert!(b1 > 0);
        assert!(b2 > b1);
        assert!(b3 > b2);
    }

    proptest! {
        #[test]
        fn signature_round_trips_and_rejects_tampering(
            secret in prop::collection::vec(any::<u8>(), 1..64),
            timestamp in 0i64..2_000_000_000i64,
            body in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            let sig = sign_outbound_webhook(&secret, timestamp, &body);
            prop_assert!(sig.starts_with("sha256="));
            prop_assert_eq!(sig.len(), "sha256=".len() + 64);
            prop_assert!(verify_outbound_webhook(&secret, timestamp, &sig, &body));

            // Different timestamp fails.
            prop_assert!(!verify_outbound_webhook(&secret, timestamp + 1, &sig, &body));

            // Different body fails.
            let mut altered = body.clone();
            altered.push(b'x');
            prop_assert!(!verify_outbound_webhook(&secret, timestamp, &sig, &altered));

            // Different secret fails.
            let mut other_secret = secret.clone();
            other_secret[0] ^= 0xff;
            prop_assert!(!verify_outbound_webhook(&other_secret, timestamp, &sig, &body));
        }

        #[test]
        fn ipv4_mapped_ipv6_matches_ipv4_ssrf_policy(a in any::<u8>(), b in any::<u8>(), c in any::<u8>(), d in any::<u8>()) {
            let v4 = Ipv4Addr::new(a, b, c, d);
            let mapped = v4.to_ipv6_mapped();
            prop_assert_eq!(is_forbidden_ip(IpAddr::V4(v4)), is_forbidden_ip(IpAddr::V6(mapped)));
        }
    }
}

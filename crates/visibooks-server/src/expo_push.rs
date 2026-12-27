//! Outbound Expo mobile push transport abstraction (issue #111).
//!
//! Three implementations are provided (mirroring [`crate::mailer`]):
//! - [`DisabledExpoPush`]: default when push is not configured; refuses sends
//!   without making any network call.
//! - [`RecordingExpoPush`]: in-memory fake for tests with configurable ticket
//!   responses and failure injection (no network).
//! - [`HttpExpoPush`]: live Expo Push API client (`https://exp.host/--/api/v2/push/send`),
//!   gated by explicit configuration.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use url::Url;
use visibooks_domain::notification::{ExpoPushMessage, ExpoPushTicket};

use crate::mailer::BoxFuture;

pub const DEFAULT_EXPO_PUSH_ENDPOINT: &str = "https://exp.host/--/api/v2/push/send";
const EXPO_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Errors returned by [`ExpoPush`] configuration or delivery.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExpoPushError {
    #[error("invalid Expo push configuration: {0}")]
    Config(String),
    #[error("Expo push transport is not configured on this server; nothing was sent")]
    Disabled,
    /// Transient / throttling / 5xx / network error: push queue retries with backoff.
    #[error("transient Expo push error ({}): {message}", status.map(|s| s.to_string()).unwrap_or_else(|| "network".into()))]
    Retryable {
        status: Option<u16>,
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// Permanent 4xx rejection or invalid response.
    #[error("Expo push rejected ({status}): {message}")]
    Rejected { status: u16, message: String },
    #[error("Expo push delivery failed: {0}")]
    Transport(String),
}

impl ExpoPushError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, ExpoPushError::Retryable { .. })
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            ExpoPushError::Retryable { retry_after_secs, .. } => *retry_after_secs,
            _ => None,
        }
    }
}

/// Outbound Expo push transport trait.
pub trait ExpoPush: Send + Sync {
    fn deliver<'a>(
        &'a self,
        messages: &'a [ExpoPushMessage],
    ) -> BoxFuture<'a, Result<Vec<ExpoPushTicket>, ExpoPushError>>;
}

/// Default transport when Expo push is not enabled: refuses every delivery
/// without making any network call (mirrors [`crate::mailer::DisabledMailer`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledExpoPush;

impl ExpoPush for DisabledExpoPush {
    fn deliver<'a>(
        &'a self,
        _messages: &'a [ExpoPushMessage],
    ) -> BoxFuture<'a, Result<Vec<ExpoPushTicket>, ExpoPushError>> {
        Box::pin(async { Err(ExpoPushError::Disabled) })
    }
}

/// Scripted behavior for the next [`RecordingExpoPush::deliver`] call.
#[derive(Debug, Clone)]
enum NextResponse {
    Tickets(Vec<ExpoPushTicket>),
    Error(ExpoPushError),
}

/// In-memory recording fake for tests (zero network).
#[derive(Debug, Clone, Default)]
pub struct RecordingExpoPush {
    batches: Arc<Mutex<Vec<Vec<ExpoPushMessage>>>>,
    queue: Arc<Mutex<std::collections::VecDeque<NextResponse>>>,
}

impl RecordingExpoPush {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns every batch of messages sent so far.
    pub fn batches(&self) -> Vec<Vec<ExpoPushMessage>> {
        self.batches.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Returns a flattened list of every message sent so far.
    pub fn sent(&self) -> Vec<ExpoPushMessage> {
        self.batches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flatten()
            .cloned()
            .collect()
    }

    pub fn count(&self) -> usize {
        self.sent().len()
    }

    pub fn clear(&self) {
        self.batches.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Enqueues a custom ticket list to return on the next `deliver` call.
    pub fn respond_next_tickets(&self, tickets: Vec<ExpoPushTicket>) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(NextResponse::Tickets(tickets));
    }

    /// Enqueues an error to return on the next `deliver` call.
    pub fn fail_next_error(&self, err: ExpoPushError) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(NextResponse::Error(err));
    }
}

impl ExpoPush for RecordingExpoPush {
    fn deliver<'a>(
        &'a self,
        messages: &'a [ExpoPushMessage],
    ) -> BoxFuture<'a, Result<Vec<ExpoPushTicket>, ExpoPushError>> {
        let msgs = messages.to_vec();
        Box::pin(async move {
            if msgs.is_empty() {
                return Ok(Vec::new());
            }
            let scripted = self.queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            match scripted {
                Some(NextResponse::Error(err)) => Err(err),
                Some(NextResponse::Tickets(tickets)) => {
                    self.batches.lock().unwrap_or_else(|e| e.into_inner()).push(msgs);
                    Ok(tickets)
                }
                None => {
                    let tickets = msgs
                        .iter()
                        .enumerate()
                        .map(|(i, _)| ExpoPushTicket {
                            status: "ok".to_owned(),
                            id: Some(format!("fake-receipt-{}", i + 1)),
                            message: None,
                            details: None,
                        })
                        .collect();
                    self.batches.lock().unwrap_or_else(|e| e.into_inner()).push(msgs);
                    Ok(tickets)
                }
            }
        })
    }
}

/// Configuration for [`HttpExpoPush`]. The optional access token is redacted
/// from [`fmt::Debug`].
#[derive(Clone)]
pub struct ExpoPushConfig {
    pub endpoint: String,
    pub access_token: Option<String>,
}

impl fmt::Debug for ExpoPushConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExpoPushConfig")
            .field("endpoint", &self.endpoint)
            .field("access_token", &self.access_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Live HTTP Expo Push API client.
#[derive(Clone)]
pub struct HttpExpoPush {
    endpoint_url: Url,
    access_token: Option<String>,
    http: reqwest::Client,
}

impl fmt::Debug for HttpExpoPush {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpExpoPush")
            .field("endpoint_url", &self.endpoint_url.as_str())
            .field("access_token", &self.access_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl HttpExpoPush {
    pub fn new(config: ExpoPushConfig) -> Result<Self, ExpoPushError> {
        let raw_endpoint = config.endpoint.trim();
        let endpoint_str = if raw_endpoint.is_empty() {
            DEFAULT_EXPO_PUSH_ENDPOINT
        } else {
            raw_endpoint
        };
        let endpoint_url = Url::parse(endpoint_str)
            .map_err(|e| ExpoPushError::Config(format!("invalid Expo push endpoint URL: {e}")))?;
        if !matches!(endpoint_url.scheme(), "http" | "https") || endpoint_url.host_str().is_none() {
            return Err(ExpoPushError::Config(
                "Expo push endpoint must use http or https with a host".into(),
            ));
        }

        let access_token = config
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let http = reqwest::Client::builder()
            .timeout(EXPO_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ExpoPushError::Config(format!("failed to build Expo HTTP client: {e}")))?;

        Ok(Self {
            endpoint_url,
            access_token,
            http,
        })
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint_url.as_str()
    }

    async fn deliver_inner(&self, messages: &[ExpoPushMessage]) -> Result<Vec<ExpoPushTicket>, ExpoPushError> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::to_vec(messages)
            .map_err(|e| ExpoPushError::Transport(format!("serialize Expo push payload: {e}")))?;

        let mut req = self
            .http
            .post(self.endpoint_url.clone())
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body);
        if let Some(ref token) = self.access_token {
            req = req.header("authorization", format!("Bearer {token}"));
        }

        let resp = req.send().await.map_err(|e| ExpoPushError::Retryable {
            status: None,
            message: format!("Expo push HTTP request failed: {e}"),
            retry_after_secs: None,
        })?;

        let status = resp.status().as_u16();
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let resp_body = resp.text().await.unwrap_or_default();

        if !(200..300).contains(&status) {
            let trimmed = resp_body.trim();
            let message = if trimmed.is_empty() {
                format!("Expo push returned HTTP {status}")
            } else {
                trimmed.chars().take(512).collect()
            };
            if status == 429 || status >= 500 {
                return Err(ExpoPushError::Retryable {
                    status: Some(status),
                    message,
                    retry_after_secs,
                });
            }
            return Err(ExpoPushError::Rejected { status, message });
        }

        let parsed: Value = serde_json::from_str(&resp_body).map_err(|e| ExpoPushError::Retryable {
            status: Some(status),
            message: format!("Expo push response was invalid JSON: {e}"),
            retry_after_secs: None,
        })?;
        let Some(data) = parsed.get("data").cloned() else {
            return Ok(Vec::new());
        };
        let tickets: Vec<ExpoPushTicket> = serde_json::from_value(data).map_err(|e| ExpoPushError::Retryable {
            status: Some(status),
            message: format!("Expo push response data had unexpected shape: {e}"),
            retry_after_secs: None,
        })?;
        Ok(tickets)
    }
}

impl ExpoPush for HttpExpoPush {
    fn deliver<'a>(
        &'a self,
        messages: &'a [ExpoPushMessage],
    ) -> BoxFuture<'a, Result<Vec<ExpoPushTicket>, ExpoPushError>> {
        Box::pin(async move { self.deliver_inner(messages).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use visibooks_domain::notification::ExpoPushTicketDetails;

    fn sample_msg() -> ExpoPushMessage {
        ExpoPushMessage {
            to: "ExponentPushToken[test_tok_1]".into(),
            title: "Invoice paid".into(),
            body: "$1,250.00 paid by Northwind LLC.".into(),
            sound: "default".into(),
            channel_id: "payments".into(),
            data: json!({ "path": "/invoices/42" }),
        }
    }

    #[tokio::test]
    async fn disabled_expo_push_refuses_without_network() {
        let client = DisabledExpoPush;
        let err = client.deliver(&[sample_msg()]).await.unwrap_err();
        assert_eq!(err, ExpoPushError::Disabled);
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn http_expo_push_validates_config_redacts_token_and_classifies_responses() {
        let secret_token = "expo-secret-token-never-log";
        let cfg = ExpoPushConfig {
            endpoint: DEFAULT_EXPO_PUSH_ENDPOINT.into(),
            access_token: Some(secret_token.into()),
        };
        assert!(!format!("{cfg:?}").contains(secret_token));
        assert!(
            HttpExpoPush::new(ExpoPushConfig {
                endpoint: "ftp://bad.example".into(),
                access_token: None,
            })
            .is_err()
        );

        #[derive(Clone)]
        struct FakeExpoState {
            next: Arc<Mutex<(StatusCode, Option<&'static str>, Value)>>,
            seen_auth: Arc<Mutex<Vec<Option<String>>>>,
            seen_bodies: Arc<Mutex<Vec<Value>>>,
        }

        async fn handler(
            State(st): State<FakeExpoState>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            st.seen_auth.lock().unwrap().push(auth);
            st.seen_bodies.lock().unwrap().push(body);
            let (status, retry_after, resp_body) = st.next.lock().unwrap().clone();
            let mut resp = (status, Json(resp_body)).into_response();
            if let Some(ra) = retry_after {
                resp.headers_mut().insert("retry-after", ra.parse().unwrap());
            }
            resp
        }

        let state = FakeExpoState {
            next: Arc::new(Mutex::new((
                StatusCode::OK,
                None,
                json!({ "data": [{ "status": "ok", "id": "receipt-abc" }] }),
            ))),
            seen_auth: Arc::new(Mutex::new(Vec::new())),
            seen_bodies: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/push/send", post(handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = HttpExpoPush::new(ExpoPushConfig {
            endpoint: format!("http://{addr}/push/send"),
            access_token: Some(secret_token.into()),
        })
        .unwrap();
        assert!(!format!("{client:?}").contains(secret_token));

        // 1. Success ticket.
        let tickets = client.deliver(&[sample_msg()]).await.unwrap();
        assert_eq!(
            tickets,
            vec![ExpoPushTicket {
                status: "ok".into(),
                id: Some("receipt-abc".into()),
                message: None,
                details: None,
            }]
        );
        assert_eq!(
            state.seen_auth.lock().unwrap()[0].as_deref(),
            Some("Bearer expo-secret-token-never-log")
        );

        // 2. DeviceNotRegistered ticket.
        *state.next.lock().unwrap() = (
            StatusCode::OK,
            None,
            json!({
                "data": [{
                    "status": "error",
                    "message": "not registered",
                    "details": { "error": "DeviceNotRegistered" }
                }]
            }),
        );
        let tickets = client.deliver(&[sample_msg()]).await.unwrap();
        assert_eq!(
            tickets[0].details,
            Some(ExpoPushTicketDetails {
                error: Some("DeviceNotRegistered".into()),
            })
        );

        // 3. 429 -> Retryable with Retry-After.
        *state.next.lock().unwrap() = (
            StatusCode::TOO_MANY_REQUESTS,
            Some("45"),
            json!({ "errors": [{ "message": "rate limited" }] }),
        );
        let err = client.deliver(&[sample_msg()]).await.unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(err.retry_after_secs(), Some(45));

        // 4. 400 -> Rejected (non-retryable).
        *state.next.lock().unwrap() = (
            StatusCode::BAD_REQUEST,
            None,
            json!({ "errors": [{ "message": "malformed payload" }] }),
        );
        let err = client.deliver(&[sample_msg()]).await.unwrap_err();
        assert!(!err.is_retryable());
        assert!(matches!(err, ExpoPushError::Rejected { status: 400, .. }));

        server.abort();
    }
}

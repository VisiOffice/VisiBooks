//! Optional model selector trait for grounded P&L report narratives (issue #110).
//!
//! The model is strictly a **selector** — never a prose writer and never given
//! ledger/database access. It receives only the closed allowlisted
//! [`NarrativeInput`] (`PL_NARRATIVE_INPUT_V1`) plus the JSON Schema for
//! `PL_NARRATIVE_SELECTION_V1`, and its returned JSON is validated by
//! [`visibooks_domain::pl_explanation::validate_narrative_selection`] before
//! the server renders any sentence.
//!
//! Unconfigured by default ([`UnconfiguredNarrativeSelector`]); no network I/O
//! occurs in tests. Integration tests inject [`FakeNarrativeSelector`].

use std::sync::Mutex;

use serde::Serialize;
use serde_json::Value;
use visibooks_domain::pl_explanation::NarrativeInput;

use crate::mailer::BoxFuture;

/// Closed allowlisted request delivered to a [`NarrativeSelector`] backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NarrativeSelectorRequest {
    pub system_prompt: String,
    pub input: NarrativeInput,
    pub schema: Value,
}

/// Raw outcome returned by a [`NarrativeSelector`] backend, carrying provider
/// telemetry even when the provider call fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeProviderResult {
    /// `Ok(json)` on a provider response (still untrusted until validated
    /// against `PL_NARRATIVE_SELECTION_V1`), or `Err(error_message)` on failure.
    pub content: Result<Value, String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub latency_ms: Option<i32>,
}

/// Model selector backend for grounded P&L report narratives.
pub trait NarrativeSelector: Send + Sync {
    fn select<'a>(&'a self, request: NarrativeSelectorRequest) -> BoxFuture<'a, NarrativeProviderResult>;

    /// Whether a real provider is behind this selector. When `false` the server
    /// skips the call and its telemetry row and falls back deterministically.
    fn is_configured(&self) -> bool {
        true
    }
}

/// Default backend: unconfigured, makes no network calls, and returns a clean
/// provider failure so the server falls back to deterministic materiality
/// ranking when AI narratives are enabled without a configured provider.
#[derive(Debug, Default)]
pub struct UnconfiguredNarrativeSelector;

impl NarrativeSelector for UnconfiguredNarrativeSelector {
    fn is_configured(&self) -> bool {
        false
    }

    fn select<'a>(&'a self, _request: NarrativeSelectorRequest) -> BoxFuture<'a, NarrativeProviderResult> {
        Box::pin(async {
            NarrativeProviderResult {
                content: Err("narrative selector provider is not configured".to_owned()),
                provider: None,
                model: None,
                input_tokens: None,
                output_tokens: None,
                latency_ms: None,
            }
        })
    }
}

/// Programmable in-memory fake [`NarrativeSelector`] for integration tests.
#[derive(Debug, Default)]
pub struct FakeNarrativeSelector {
    responses: Mutex<Vec<NarrativeProviderResult>>,
    requests: Mutex<Vec<NarrativeSelectorRequest>>,
}

impl FakeNarrativeSelector {
    pub fn with_responses(responses: Vec<NarrativeProviderResult>) -> Self {
        Self {
            responses: Mutex::new(responses),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn push_response(&self, response: NarrativeProviderResult) {
        self.responses.lock().unwrap_or_else(|e| e.into_inner()).push(response);
    }

    pub fn recorded_requests(&self) -> Vec<NarrativeSelectorRequest> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn call_count(&self) -> usize {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl NarrativeSelector for FakeNarrativeSelector {
    fn select<'a>(&'a self, request: NarrativeSelectorRequest) -> BoxFuture<'a, NarrativeProviderResult> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(request);
        let mut queue = self.responses.lock().unwrap_or_else(|e| e.into_inner());
        let resp = if queue.is_empty() {
            NarrativeProviderResult {
                content: Err("fake narrative selector has no queued responses".to_owned()),
                provider: Some("fake".to_owned()),
                model: Some("fake-test".to_owned()),
                input_tokens: None,
                output_tokens: None,
                latency_ms: Some(1),
            }
        } else {
            queue.remove(0)
        };
        Box::pin(async move { resp })
    }
}

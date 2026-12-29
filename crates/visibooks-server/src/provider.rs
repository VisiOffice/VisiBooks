//! Provider adapter abstraction for bank/card feeds.
//!
//! Only [`CsvAdapter`] is registered by default; external provider integrations
//! (`stripe_fc`, `mercury`, `ramp`, `stripe_balance`) are added by issues
//! #41-#44 and return [`ProviderError::NotAvailable`] until then. Tests can
//! register [`FakeProviderAdapter`] to exercise credential verification,
//! rotation, and account linking without network I/O.
//!
//! SEAM(#41, #42, #43, #44): Whenever a live provider sync receives a closing
//! balance for a feed account, call
//! `visibooks_store::balance_checks::record_from_feed_sync(tx, company_id, feed_account_id, check_date, provider_balance_net_debit, now)`
//! so the balance check invariant and `report.exceptions` track it automatically.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use visibooks_domain::connection::{FeedAccountKind, Provider, ProviderCredentials};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Account metadata reported by a provider adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAccount {
    pub external_account_id: String,
    pub name: String,
    pub kind: FeedAccountKind,
    pub mask: Option<String>,
    pub currency: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider '{0}' is not available yet")]
    NotAvailable(Provider),
    #[error("provider rejected credentials: {0}")]
    Rejected(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Provider-agnostic adapter implemented per bank/card aggregator.
pub trait ProviderAdapter: Send + Sync {
    fn provider(&self) -> Provider;

    fn list_accounts<'a>(
        &'a self,
        credentials: Option<&'a ProviderCredentials>,
    ) -> BoxFuture<'a, Result<Vec<ProviderAccount>, ProviderError>>;

    fn verify_credentials<'a>(
        &'a self,
        credentials: &'a ProviderCredentials,
    ) -> BoxFuture<'a, Result<(), ProviderError>>;
}

/// Built-in adapter for CSV connections. CSV feeds attach directly to chosen
/// company GL accounts and hold no external credentials.
pub struct CsvAdapter;

impl ProviderAdapter for CsvAdapter {
    fn provider(&self) -> Provider {
        Provider::Csv
    }

    fn list_accounts<'a>(
        &'a self,
        _credentials: Option<&'a ProviderCredentials>,
    ) -> BoxFuture<'a, Result<Vec<ProviderAccount>, ProviderError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn verify_credentials<'a>(
        &'a self,
        _credentials: &'a ProviderCredentials,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Registry of active provider adapters held by [`crate::AppState`].
#[derive(Clone)]
pub struct ProviderRegistry {
    adapters: HashMap<Provider, Arc<dyn ProviderAdapter>>,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        let mut adapters: HashMap<Provider, Arc<dyn ProviderAdapter>> = HashMap::new();
        adapters.insert(Provider::Csv, Arc::new(CsvAdapter));
        Self { adapters }
    }
}

impl ProviderRegistry {
    pub fn with_adapter(mut self, adapter: Arc<dyn ProviderAdapter>) -> Self {
        self.adapters.insert(adapter.provider(), adapter);
        self
    }

    pub fn get(&self, provider: Provider) -> Result<Arc<dyn ProviderAdapter>, ProviderError> {
        self.adapters
            .get(&provider)
            .cloned()
            .ok_or(ProviderError::NotAvailable(provider))
    }
}

/// In-memory fake [`ProviderAdapter`] for integration tests.
pub struct FakeProviderAdapter {
    provider: Provider,
    state: Mutex<FakeProviderState>,
}

struct FakeProviderState {
    accounts: Vec<ProviderAccount>,
    reject_reason: Option<String>,
    verify_calls: usize,
    list_calls: usize,
}

impl FakeProviderAdapter {
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            state: Mutex::new(FakeProviderState {
                accounts: Vec::new(),
                reject_reason: None,
                verify_calls: 0,
                list_calls: 0,
            }),
        }
    }

    pub fn set_accounts(&self, accounts: Vec<ProviderAccount>) {
        self.state.lock().unwrap().accounts = accounts;
    }

    pub fn accept_credentials(&self) {
        self.state.lock().unwrap().reject_reason = None;
    }

    pub fn reject_credentials(&self, reason: impl Into<String>) {
        self.state.lock().unwrap().reject_reason = Some(reason.into());
    }

    pub fn verify_calls(&self) -> usize {
        self.state.lock().unwrap().verify_calls
    }

    pub fn list_calls(&self) -> usize {
        self.state.lock().unwrap().list_calls
    }
}

impl ProviderAdapter for FakeProviderAdapter {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn list_accounts<'a>(
        &'a self,
        _credentials: Option<&'a ProviderCredentials>,
    ) -> BoxFuture<'a, Result<Vec<ProviderAccount>, ProviderError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.list_calls += 1;
            if let Some(ref reason) = st.reject_reason {
                return Err(ProviderError::Rejected(reason.clone()));
            }
            Ok(st.accounts.clone())
        })
    }

    fn verify_credentials<'a>(
        &'a self,
        _credentials: &'a ProviderCredentials,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.verify_calls += 1;
            if let Some(ref reason) = st.reject_reason {
                return Err(ProviderError::Rejected(reason.clone()));
            }
            Ok(())
        })
    }
}

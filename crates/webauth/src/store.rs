use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};

use crate::{Clock, Session};

/// Boxed future alias used by object-safe [`SessionStore`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error returned by a [`SessionStore`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Returned when a store does not implement back-channel session ending.
    #[error("webauth: the session store does not support ending sessions by issuer sign-in")]
    Unsupported,
    /// Any other backend error.
    #[error("{0}")]
    Other(String),
}

impl StoreError {
    pub fn other(err: impl std::fmt::Display) -> Self {
        Self::Other(err.to_string())
    }
}

/// Persists live app sessions across requests and restarts.
///
/// Implementations must be safe for concurrent use (`Send + Sync`).
/// To support OpenID Connect Back-Channel Logout 1.0, override
/// [`SessionStore::supports_end_sessions`] to return `true` and implement
/// [`SessionStore::end_sessions`]. Both [`MemoryStore`] and [`crate::PgStore`]
/// support it.
pub trait SessionStore: Send + Sync {
    /// Returns the live session for `id`, or `Ok(None)` when absent or expired.
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>>;

    /// Stores or replaces `session` under `session.id`.
    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>>;

    /// Removes the session for `id` and returns the removed session, or `Ok(None)` if absent.
    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>>;

    /// Removes all sessions whose `expires` is at or before `now`.
    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>>;

    /// Reports whether this store implements [`SessionStore::end_sessions`].
    fn supports_end_sessions(&self) -> bool {
        false
    }

    /// Deletes and returns the sessions of `issuer` that match.
    ///
    /// With non-empty `sid`, deletes sessions created from that issuer sign-in
    /// (and, when `subject` is also non-empty, only that subject's). Without
    /// `sid`, deletes every session of `subject`. When both are empty, returns
    /// an empty list.
    fn end_sessions<'a>(
        &'a self,
        _issuer: &'a str,
        _subject: &'a str,
        _sid: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async { Err(StoreError::Unsupported) })
    }
}

/// In-memory [`SessionStore`]. Sessions do not survive a restart.
pub struct MemoryStore {
    sessions: Mutex<HashMap<String, Session>>,
    clock: Clock,
}

impl MemoryStore {
    /// Creates an in-memory session store using [`Utc::now`] as its clock.
    pub fn new() -> Self {
        Self::with_clock(Arc::new(Utc::now))
    }

    /// Creates an in-memory session store using a custom clock (for tests).
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            clock,
        }
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore for MemoryStore {
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            if id.is_empty() {
                return Ok(None);
            }
            let now = (self.clock)();
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = guard.get(id) else {
                return Ok(None);
            };
            if now >= session.expires {
                guard.remove(id);
                return Ok(None);
            }
            Ok(Some(session.clone()))
        })
    }

    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>> {
        let session = session.clone();
        Box::pin(async move {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(session.id.clone(), session);
            Ok(())
        })
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            if id.is_empty() {
                return Ok(None);
            }
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            Ok(guard.remove(id))
        })
    }

    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, s| now < s.expires);
            Ok(())
        })
    }

    fn supports_end_sessions(&self) -> bool {
        true
    }

    fn end_sessions<'a>(
        &'a self,
        issuer: &'a str,
        subject: &'a str,
        sid: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async move {
            if subject.is_empty() && sid.is_empty() {
                return Ok(Vec::new());
            }
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = Vec::new();
            guard.retain(|_, s| {
                let matches = s.identity.issuer == issuer
                    && (sid.is_empty() || s.sid == sid)
                    && (subject.is_empty() || s.identity.subject == subject);
                if matches {
                    removed.push(s.clone());
                    false
                } else {
                    true
                }
            });
            Ok(removed)
        })
    }
}

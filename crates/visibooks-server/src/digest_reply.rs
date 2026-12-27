//! SEAM(#126): Daily digest reply intake from the inbound email webhook.
//!
//! Issue #126 is building daily digests and reply handling in parallel. Until
//! it lands, [`lookup_company`] returns `Ok(None)` and [`receive`] returns
//! `NotFound`, so unrecognized digest-reply tokens answer with 404.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use visibooks_store::Tx;

use crate::commands::{CommandError, Cx};

/// Metadata from the inbound email envelope passed to `digest_reply::receive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestReplyEnvelope {
    pub token: String,
    pub from: String,
    pub header_from: Option<String>,
    pub sender_auth: Option<String>,
    pub subject: Option<String>,
    pub auto_submitted: bool,
    pub received_at: Option<DateTime<Utc>>,
}

/// Body text/HTML extracted from the inbound reply email (truncated to the
/// Rails limits of 50,000 text chars / 200,000 HTML chars).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestReplyBody {
    pub text_body: String,
    pub html_body: String,
}

/// Outcome returned when #126 accepts a digest reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestReplyOutcome {
    pub accepted: bool,
}

/// SEAM(#126): Resolve a daily digest `reply_token` to its target company id.
/// Returns `Ok(None)` until #126 adds the `digest_emails` table and lookup.
pub async fn lookup_company(_tx: &mut Tx, _token: &str) -> anyhow::Result<Option<Uuid>> {
    // SEAM(#126): look up `digest_emails` by `reply_token` once #126 lands.
    Ok(None)
}

/// SEAM(#126): Receive and enqueue/apply a daily digest reply inside a command
/// transaction (`digest_reply::receive(cx, envelope, body)`).
pub async fn receive(
    _cx: &mut Cx<'_>,
    _envelope: &DigestReplyEnvelope,
    _body: &DigestReplyBody,
) -> Result<DigestReplyOutcome, CommandError> {
    // SEAM(#126): handle daily digest reply once #126 lands.
    Err(CommandError::NotFound("digest_reply_token"))
}

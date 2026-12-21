//! Pure rules for suite membership webhooks, organisation invitations,
//! pending-grant matching, and paid seat refusals (issue #231).

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::organisation::{OrgRole, normalize_email};

type HmacSha256 = Hmac<Sha256>;

/// Maximum allowed clock skew (in seconds) between `Visi-Webhook-Timestamp`
/// and the receiver's clock, in either direction (5 minutes).
pub const WEBHOOK_MAX_SKEW_SECS: i64 = 300;

/// Errors when verifying an inbound suite membership webhook request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookVerifyError {
    #[error("missing webhook timestamp header")]
    MissingTimestamp,
    #[error("invalid webhook timestamp header")]
    InvalidTimestamp,
    #[error("webhook timestamp is outside the allowed 5-minute window")]
    StaleTimestamp,
    #[error("missing webhook signature header")]
    MissingSignature,
    #[error("invalid webhook signature")]
    InvalidSignature,
}

impl WebhookVerifyError {
    pub fn code(&self) -> &'static str {
        match self {
            WebhookVerifyError::MissingTimestamp => "missing_webhook_timestamp",
            WebhookVerifyError::InvalidTimestamp => "invalid_webhook_timestamp",
            WebhookVerifyError::StaleTimestamp => "stale_webhook_timestamp",
            WebhookVerifyError::MissingSignature => "missing_webhook_signature",
            WebhookVerifyError::InvalidSignature => "invalid_webhook_signature",
        }
    }
}

/// Computes `v1=<lowercase hex HMAC-SHA256(secret, "{timestamp}.{body}")>`.
pub fn sign_webhook(secret: &[u8], timestamp: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    format!("v1={}", hex::encode(tag))
}

/// Verifies `Visi-Webhook-Timestamp` and `Visi-Webhook-Signature` against one
/// or more accepted secrets in constant time.
///
/// Always run this on the raw request body *before* parsing JSON.
pub fn verify_webhook_signature(
    secrets: &[&[u8]],
    timestamp_header: Option<&str>,
    signature_header: Option<&str>,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> Result<(), WebhookVerifyError> {
    let ts_str = timestamp_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(WebhookVerifyError::MissingTimestamp)?;
    let ts: i64 = ts_str.parse().map_err(|_| WebhookVerifyError::InvalidTimestamp)?;
    let diff = now.timestamp().abs_diff(ts);
    if diff > WEBHOOK_MAX_SKEW_SECS as u64 {
        return Err(WebhookVerifyError::StaleTimestamp);
    }

    let sig = signature_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(WebhookVerifyError::MissingSignature)?;
    let sig_bytes = sig.as_bytes();

    // Check every configured secret without short-circuiting so rotation does
    // not leak which secret matched.
    let mut matched = false;
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        let expected = sign_webhook(secret, ts_str, raw_body);
        if bool::from(expected.as_bytes().ct_eq(sig_bytes)) {
            matched = true;
        }
    }
    if matched {
        Ok(())
    } else {
        Err(WebhookVerifyError::InvalidSignature)
    }
}

/// Raw JSON shape of a suite membership webhook delivery.
/// Unknown fields are intentionally ignored per the suite contract.
#[derive(Debug, Clone, Deserialize)]
pub struct RawWebhookEvent {
    pub id: Uuid,
    #[serde(rename = "type")]
    pub event_type: String,
    pub occurred_at: DateTime<Utc>,
    pub organisation_id: Uuid,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub old_role: Option<String>,
}

/// Validated suite membership webhook event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookEvent {
    MemberJoined {
        id: Uuid,
        occurred_at: DateTime<Utc>,
        organisation_id: Uuid,
        sub: String,
        role: OrgRole,
    },
    MemberLeft {
        id: Uuid,
        occurred_at: DateTime<Utc>,
        organisation_id: Uuid,
        sub: String,
    },
    MemberRoleChanged {
        id: Uuid,
        occurred_at: DateTime<Utc>,
        organisation_id: Uuid,
        sub: String,
        role: OrgRole,
        old_role: OrgRole,
    },
    AppEnabled {
        id: Uuid,
        occurred_at: DateTime<Utc>,
        organisation_id: Uuid,
    },
    AppDisabled {
        id: Uuid,
        occurred_at: DateTime<Utc>,
        organisation_id: Uuid,
    },
}

impl WebhookEvent {
    pub fn id(&self) -> Uuid {
        match self {
            WebhookEvent::MemberJoined { id, .. }
            | WebhookEvent::MemberLeft { id, .. }
            | WebhookEvent::MemberRoleChanged { id, .. }
            | WebhookEvent::AppEnabled { id, .. }
            | WebhookEvent::AppDisabled { id, .. } => *id,
        }
    }

    pub fn event_type(&self) -> &'static str {
        match self {
            WebhookEvent::MemberJoined { .. } => "member.joined",
            WebhookEvent::MemberLeft { .. } => "member.left",
            WebhookEvent::MemberRoleChanged { .. } => "member.role_changed",
            WebhookEvent::AppEnabled { .. } => "app.enabled",
            WebhookEvent::AppDisabled { .. } => "app.disabled",
        }
    }

    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            WebhookEvent::MemberJoined { occurred_at, .. }
            | WebhookEvent::MemberLeft { occurred_at, .. }
            | WebhookEvent::MemberRoleChanged { occurred_at, .. }
            | WebhookEvent::AppEnabled { occurred_at, .. }
            | WebhookEvent::AppDisabled { occurred_at, .. } => *occurred_at,
        }
    }

    pub fn organisation_id(&self) -> Uuid {
        match self {
            WebhookEvent::MemberJoined { organisation_id, .. }
            | WebhookEvent::MemberLeft { organisation_id, .. }
            | WebhookEvent::MemberRoleChanged { organisation_id, .. }
            | WebhookEvent::AppEnabled { organisation_id, .. }
            | WebhookEvent::AppDisabled { organisation_id, .. } => *organisation_id,
        }
    }
}

/// Errors when validating a parsed suite membership webhook payload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookPayloadError {
    #[error("invalid webhook JSON payload: {0}")]
    InvalidJson(String),
    #[error("Visi-Webhook-Id header does not match payload id")]
    HeaderIdMismatch,
    #[error("unknown webhook event type: {0}")]
    UnknownEventType(String),
    #[error("webhook payload missing required field '{0}'")]
    MissingField(&'static str),
    #[error("webhook payload contains invalid role '{0}'")]
    InvalidRole(String),
}

impl WebhookPayloadError {
    pub fn code(&self) -> &'static str {
        match self {
            WebhookPayloadError::InvalidJson(_) => "invalid_webhook_payload",
            WebhookPayloadError::HeaderIdMismatch => "webhook_id_mismatch",
            WebhookPayloadError::UnknownEventType(_) => "unknown_webhook_event_type",
            WebhookPayloadError::MissingField(_) => "missing_webhook_field",
            WebhookPayloadError::InvalidRole(_) => "invalid_webhook_role",
        }
    }
}

/// Parses and validates a verified raw webhook body.
pub fn parse_webhook_event(
    header_id: Option<&str>,
    raw_body: &[u8],
) -> Result<WebhookEvent, WebhookPayloadError> {
    let raw: RawWebhookEvent =
        serde_json::from_slice(raw_body).map_err(|e| WebhookPayloadError::InvalidJson(e.to_string()))?;

    if let Some(hdr) = header_id.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed_hdr = Uuid::parse_str(hdr).map_err(|_| WebhookPayloadError::HeaderIdMismatch)?;
        if parsed_hdr != raw.id {
            return Err(WebhookPayloadError::HeaderIdMismatch);
        }
    }

    let require_sub = |sub: Option<String>| -> Result<String, WebhookPayloadError> {
        sub.map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or(WebhookPayloadError::MissingField("sub"))
    };

    let require_role = |field: &'static str, val: Option<String>| -> Result<OrgRole, WebhookPayloadError> {
        let s = val
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or(WebhookPayloadError::MissingField(field))?;
        OrgRole::parse(&s).ok_or(WebhookPayloadError::InvalidRole(s))
    };

    match raw.event_type.as_str() {
        "member.joined" => Ok(WebhookEvent::MemberJoined {
            id: raw.id,
            occurred_at: raw.occurred_at,
            organisation_id: raw.organisation_id,
            sub: require_sub(raw.sub)?,
            role: require_role("role", raw.role)?,
        }),
        "member.left" => Ok(WebhookEvent::MemberLeft {
            id: raw.id,
            occurred_at: raw.occurred_at,
            organisation_id: raw.organisation_id,
            sub: require_sub(raw.sub)?,
        }),
        "member.role_changed" => Ok(WebhookEvent::MemberRoleChanged {
            id: raw.id,
            occurred_at: raw.occurred_at,
            organisation_id: raw.organisation_id,
            sub: require_sub(raw.sub)?,
            role: require_role("role", raw.role)?,
            old_role: require_role("old_role", raw.old_role)?,
        }),
        "app.enabled" => Ok(WebhookEvent::AppEnabled {
            id: raw.id,
            occurred_at: raw.occurred_at,
            organisation_id: raw.organisation_id,
        }),
        "app.disabled" => Ok(WebhookEvent::AppDisabled {
            id: raw.id,
            occurred_at: raw.occurred_at,
            organisation_id: raw.organisation_id,
        }),
        other => Err(WebhookPayloadError::UnknownEventType(other.to_owned())),
    }
}

/// Validates and normalizes one plain email address (trimmed, lowercase).
pub fn validate_email(raw: &str) -> Result<String, &'static str> {
    let normalized = normalize_email(raw);
    if normalized.is_empty() || normalized.len() > 254 {
        return Err("email must be between 1 and 254 characters");
    }
    if normalized
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'<' | b'>' | b'"'))
    {
        return Err("email must be a single plain email address");
    }
    let Some((local, domain)) = normalized.split_once('@') else {
        return Err("email must contain '@'");
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return Err("email address is not valid");
    }
    Ok(normalized)
}

/// Pure facts needed to verify whether an authenticated person may turn a
/// pending grant into a real company grant.
#[derive(Debug, Clone)]
pub struct PendingGrantClaimCheck<'a> {
    pub pending_invitation_id: Uuid,
    pub pending_email: &'a str,
    pub pending_organisation_id: Uuid,
    pub pending_expires_at: Option<DateTime<Utc>>,
    pub pending_accepted_at: Option<DateTime<Utc>>,
    pub company_organisation_id: Option<Uuid>,
    pub requested_invitation_id: Uuid,
    pub expected_organisation_id: Option<Uuid>,
    pub verified_email: &'a str,
    pub is_confirmed_org_member: bool,
    pub now: DateTime<Utc>,
}

/// Why a pending grant cannot be turned into a real grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PendingGrantClaimError {
    #[error("This invitation has already been accepted.")]
    AlreadyAccepted,
    #[error("This invitation has expired. Ask an owner or admin to send a new invitation.")]
    Expired,
    #[error("The invitation id does not match this pending grant.")]
    InvitationMismatch,
    #[error("This invitation belongs to a different organisation.")]
    OrganisationMismatch,
    #[error("You must be a current member of the organisation with VisiBooks enabled to accept this invitation.")]
    NotOrganisationMember,
    #[error("This invitation was sent to a different email address.")]
    EmailMismatch,
}

impl PendingGrantClaimError {
    pub fn code(self) -> &'static str {
        match self {
            PendingGrantClaimError::AlreadyAccepted => "invitation_already_accepted",
            PendingGrantClaimError::Expired => "invitation_expired",
            PendingGrantClaimError::InvitationMismatch => "invitation_mismatch",
            PendingGrantClaimError::OrganisationMismatch => "invitation_organisation_mismatch",
            PendingGrantClaimError::NotOrganisationMember => "not_organisation_member",
            PendingGrantClaimError::EmailMismatch => "invitation_email_mismatch",
        }
    }
}

/// Verifies every invariant before turning a pending grant into a real grant:
/// exact invitation id, matching organisation, confirmed live membership,
/// matching verified email, not expired, and not already accepted.
pub fn check_pending_grant_claim(c: &PendingGrantClaimCheck<'_>) -> Result<(), PendingGrantClaimError> {
    if c.pending_accepted_at.is_some() {
        return Err(PendingGrantClaimError::AlreadyAccepted);
    }
    if c.pending_invitation_id != c.requested_invitation_id {
        return Err(PendingGrantClaimError::InvitationMismatch);
    }
    if c.company_organisation_id != Some(c.pending_organisation_id) {
        return Err(PendingGrantClaimError::OrganisationMismatch);
    }
    if let Some(expected_org) = c.expected_organisation_id
        && expected_org != c.pending_organisation_id
    {
        return Err(PendingGrantClaimError::OrganisationMismatch);
    }
    if !c.is_confirmed_org_member {
        return Err(PendingGrantClaimError::NotOrganisationMember);
    }
    let pending_email = normalize_email(c.pending_email);
    let verified_email = normalize_email(c.verified_email);
    if pending_email.is_empty() || verified_email.is_empty() || pending_email != verified_email {
        return Err(PendingGrantClaimError::EmailMismatch);
    }
    if c.pending_expires_at.is_some_and(|exp| exp <= c.now) {
        return Err(PendingGrantClaimError::Expired);
    }
    Ok(())
}

/// Maps a suite refusal error code from `POST /api/apps/organisation-invitations`
/// to a stable code and a plain sentence for owners/admins.
pub fn invitation_refusal(suite_code: Option<&str>) -> (&'static str, &'static str) {
    match suite_code {
        Some("invalid_email") => ("invalid_email", "That email address is not valid."),
        Some("invalid_role") => ("invalid_role", "The suite only allows inviting organisation members."),
        Some("invalid_open_url") => (
            "invalid_open_url",
            "The invitation return link is not configured for this app.",
        ),
        Some("app_not_permitted") => (
            "app_not_permitted",
            "VisiBooks is not permitted to send organisation invitations in the suite.",
        ),
        Some("signin_required") => (
            "signin_required",
            "Please sign in to VisiBooks again before inviting someone.",
        ),
        Some("inviter_not_admin") => (
            "inviter_not_admin",
            "Only an organisation owner or admin can invite new people to this organisation.",
        ),
        Some("app_not_enabled") => (
            "app_not_enabled",
            "VisiBooks is not switched on for this organisation.",
        ),
        Some("not_found") => (
            "suite_not_found",
            "The organisation or inviter account could not be found in the suite.",
        ),
        Some("invalid_organisation_id") => (
            "invalid_organisation_id",
            "The company's organisation id is not valid in the suite.",
        ),
        Some("too_many_attempts") => (
            "too_many_attempts",
            "Too many invitation requests were sent recently. Please try again later.",
        ),
        Some("too_many_invitations") => (
            "too_many_invitations",
            "This organisation has reached its invitation limit. Wait for pending invitations to be accepted or expire before inviting more people.",
        ),
        Some("mail_unavailable") => (
            "mail_unavailable",
            "The suite email service is temporarily unavailable. Please try again in a minute.",
        ),
        _ => (
            "invitation_refused",
            "The suite refused to create this invitation. Please try again or invite the person in the admin console.",
        ),
    }
}

/// Maps a suite refusal error code from `POST /api/apps/organisation-seats`
/// to a stable code and a plain sentence for owners/admins.
pub fn seat_refusal(suite_code: Option<&str>) -> (&'static str, &'static str) {
    match suite_code {
        Some("seats_not_allowed") => (
            "seats_not_allowed",
            "Automatic seat additions are turned off for this organisation. Ask an owner to turn on \"Apps can add seats\" or add a seat on the Billing page.",
        ),
        Some("seat_limit_reached") => (
            "seat_limit_reached",
            "This organisation has reached the maximum seat cap allowed for apps. Ask an owner to raise the seat cap or add a seat on the Billing page.",
        ),
        Some("no_payment_method") => (
            "no_payment_method",
            "This organisation does not have a payment method on file. Ask an owner to add a payment method on the Billing page before adding another seat.",
        ),
        Some("no_subscription") => (
            "no_subscription",
            "This organisation does not have an active subscription. Ask an owner to set up billing on the Billing page.",
        ),
        Some("subscription_past_due") => (
            "subscription_past_due",
            "This organisation's subscription payment is past due. Ask an owner to update billing on the Billing page.",
        ),
        Some("app_not_permitted") => (
            "app_not_permitted",
            "VisiBooks is not permitted to add paid seats for this organisation.",
        ),
        Some("not_a_member") => (
            "not_a_member",
            "This person is not a current member of the organisation, so a seat could not be added.",
        ),
        Some("billing_provider_unavailable") | Some("billing_unavailable") => (
            "billing_unavailable",
            "The billing service is temporarily unavailable. Ask an owner to check seats on the Billing page.",
        ),
        _ => (
            "seat_refused",
            "A paid seat could not be added automatically. Ask an owner to check seats on the Billing page.",
        ),
    }
}

/// Summary of a paid-seat check returned alongside grant creation or invitation acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SeatOutcomeSummary {
    Added {
        added: bool,
        seat_count: i64,
        seats_used: i64,
        max_seats: Option<i64>,
    },
    Covered {
        added: bool,
        seat_count: i64,
        seats_used: i64,
        max_seats: Option<i64>,
    },
    Refused {
        added: bool,
        code: &'static str,
        message: &'static str,
    },
    Unavailable {
        added: bool,
        code: &'static str,
        message: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use proptest::prelude::*;

    #[test]
    fn webhook_signature_verifies_and_rejects_bad_or_stale() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let secret = b"test-signing-secret-32-bytes-long";
        let body = br#"{"id":"0b8f6d5e-5d5c-4e55-9a8c-2f5a0b1c9e11","type":"app.enabled"}"#;
        let ts = now.timestamp().to_string();
        let sig = sign_webhook(secret, &ts, body);

        assert_eq!(
            verify_webhook_signature(&[secret], Some(&ts), Some(&sig), body, now),
            Ok(())
        );

        // Secret rotation: old secret still accepted when listed alongside new secret.
        let new_secret = b"rotated-new-secret-32-bytes-long!";
        assert_eq!(
            verify_webhook_signature(&[new_secret, secret], Some(&ts), Some(&sig), body, now),
            Ok(())
        );

        // Tampered body fails.
        assert_eq!(
            verify_webhook_signature(&[secret], Some(&ts), Some(&sig), b"{}", now),
            Err(WebhookVerifyError::InvalidSignature)
        );

        // Wrong signature fails.
        assert_eq!(
            verify_webhook_signature(&[secret], Some(&ts), Some("v1=0000"), body, now),
            Err(WebhookVerifyError::InvalidSignature)
        );

        // Boundary skew: exactly +/- 300s is accepted, +/- 301s is stale.
        for delta in [-300, 300] {
            let edge_ts = (now + Duration::seconds(delta)).timestamp().to_string();
            let edge_sig = sign_webhook(secret, &edge_ts, body);
            assert_eq!(
                verify_webhook_signature(&[secret], Some(&edge_ts), Some(&edge_sig), body, now),
                Ok(())
            );
        }
        for delta in [-301, 301] {
            let stale_ts = (now + Duration::seconds(delta)).timestamp().to_string();
            let stale_sig = sign_webhook(secret, &stale_ts, body);
            assert_eq!(
                verify_webhook_signature(&[secret], Some(&stale_ts), Some(&stale_sig), body, now),
                Err(WebhookVerifyError::StaleTimestamp)
            );
        }

        // Missing/invalid headers.
        assert_eq!(
            verify_webhook_signature(&[secret], None, Some(&sig), body, now),
            Err(WebhookVerifyError::MissingTimestamp)
        );
        assert_eq!(
            verify_webhook_signature(&[secret], Some("not-a-number"), Some(&sig), body, now),
            Err(WebhookVerifyError::InvalidTimestamp)
        );
        assert_eq!(
            verify_webhook_signature(&[secret], Some(&ts), None, body, now),
            Err(WebhookVerifyError::MissingSignature)
        );
    }

    #[test]
    fn parse_webhook_event_handles_all_five_types_and_ignores_unknown_fields() {
        let id = Uuid::new_v4();
        let org_id = Uuid::new_v4();
        let occurred = "2026-12-18T14:31:18.834722Z";

        let joined_json = serde_json::json!({
            "id": id,
            "type": "member.joined",
            "occurred_at": occurred,
            "organisation_id": org_id,
            "sub": "sub-1",
            "role": "member",
            "future_extra_field": { "ignored": true }
        })
        .to_string();
        let ev = parse_webhook_event(Some(&id.to_string()), joined_json.as_bytes()).unwrap();
        assert!(matches!(
            ev,
            WebhookEvent::MemberJoined {
                role: OrgRole::Member,
                ..
            }
        ));

        let left_json = serde_json::json!({
            "id": id,
            "type": "member.left",
            "occurred_at": occurred,
            "organisation_id": org_id,
            "sub": "sub-1"
        })
        .to_string();
        assert!(matches!(
            parse_webhook_event(Some(&id.to_string()), left_json.as_bytes()).unwrap(),
            WebhookEvent::MemberLeft { .. }
        ));

        let role_changed_json = serde_json::json!({
            "id": id,
            "type": "member.role_changed",
            "occurred_at": occurred,
            "organisation_id": org_id,
            "sub": "sub-1",
            "role": "admin",
            "old_role": "member"
        })
        .to_string();
        assert!(matches!(
            parse_webhook_event(Some(&id.to_string()), role_changed_json.as_bytes()).unwrap(),
            WebhookEvent::MemberRoleChanged {
                role: OrgRole::Admin,
                old_role: OrgRole::Member,
                ..
            }
        ));

        for (ty, expected) in [("app.enabled", "app.enabled"), ("app.disabled", "app.disabled")] {
            let body = serde_json::json!({
                "id": id,
                "type": ty,
                "occurred_at": occurred,
                "organisation_id": org_id
            })
            .to_string();
            let ev = parse_webhook_event(Some(&id.to_string()), body.as_bytes()).unwrap();
            assert_eq!(ev.event_type(), expected);
        }

        // Header id mismatch rejected.
        let other_id = Uuid::new_v4().to_string();
        assert_eq!(
            parse_webhook_event(Some(&other_id), left_json.as_bytes()),
            Err(WebhookPayloadError::HeaderIdMismatch)
        );
    }

    #[test]
    fn pending_grant_claim_enforces_invitation_email_and_organisation_match() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let inv_id = Uuid::new_v4();
        let org_id = Uuid::new_v4();
        let base = PendingGrantClaimCheck {
            pending_invitation_id: inv_id,
            pending_email: "Worker@Example.Test",
            pending_organisation_id: org_id,
            pending_expires_at: Some(now + Duration::days(7)),
            pending_accepted_at: None,
            company_organisation_id: Some(org_id),
            requested_invitation_id: inv_id,
            expected_organisation_id: Some(org_id),
            verified_email: "  worker@example.test ",
            is_confirmed_org_member: true,
            now,
        };
        assert_eq!(check_pending_grant_claim(&base), Ok(()));

        // Wrong invitation id.
        let mut wrong_inv = base.clone();
        wrong_inv.requested_invitation_id = Uuid::new_v4();
        assert_eq!(
            check_pending_grant_claim(&wrong_inv),
            Err(PendingGrantClaimError::InvitationMismatch)
        );

        // Wrong email.
        let mut wrong_email = base.clone();
        wrong_email.verified_email = "other@example.test";
        assert_eq!(
            check_pending_grant_claim(&wrong_email),
            Err(PendingGrantClaimError::EmailMismatch)
        );

        // Wrong organisation.
        let mut wrong_org = base.clone();
        wrong_org.expected_organisation_id = Some(Uuid::new_v4());
        assert_eq!(
            check_pending_grant_claim(&wrong_org),
            Err(PendingGrantClaimError::OrganisationMismatch)
        );

        // Not a confirmed member of the org.
        let mut not_member = base.clone();
        not_member.is_confirmed_org_member = false;
        assert_eq!(
            check_pending_grant_claim(&not_member),
            Err(PendingGrantClaimError::NotOrganisationMember)
        );

        // Expired.
        let mut expired = base.clone();
        expired.pending_expires_at = Some(now);
        assert_eq!(
            check_pending_grant_claim(&expired),
            Err(PendingGrantClaimError::Expired)
        );

        // Already accepted.
        let mut accepted = base.clone();
        accepted.pending_accepted_at = Some(now - Duration::minutes(1));
        assert_eq!(
            check_pending_grant_claim(&accepted),
            Err(PendingGrantClaimError::AlreadyAccepted)
        );
    }

    #[test]
    fn seat_and_invitation_refusals_return_plain_sentences() {
        for key in ["seats_not_allowed", "seat_limit_reached", "no_payment_method"] {
            let (code, msg) = seat_refusal(Some(key));
            assert_eq!(code, key);
            assert!(msg.ends_with('.'));
            assert!(msg.contains("Billing"));
        }
        for key in [
            "inviter_not_admin",
            "signin_required",
            "app_not_enabled",
            "too_many_invitations",
            "mail_unavailable",
        ] {
            let (code, msg) = invitation_refusal(Some(key));
            assert_eq!(code, key);
            assert!(msg.ends_with('.'));
        }
    }

    #[test]
    fn email_validation_accepts_plain_and_rejects_malformed() {
        assert_eq!(validate_email("  Alice@Example.Test "), Ok("alice@example.test".into()));
        assert!(validate_email("").is_err());
        assert!(validate_email("no-at-sign").is_err());
        assert!(validate_email("a@b").is_err());
        assert!(validate_email("a@b..c").is_err());
        assert!(validate_email("a b@example.test").is_err());
        assert!(validate_email("a@example.test,b@example.test").is_err());
        assert!(validate_email("Alice <alice@example.test>").is_err());
    }

    proptest! {
        #[test]
        fn sign_and_verify_roundtrips_for_any_body_and_secret(
            secret in prop::collection::vec(any::<u8>(), 1..64),
            body in prop::collection::vec(any::<u8>(), 0..512),
            skew in -300i64..=300i64,
        ) {
            let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
            let ts = (now + Duration::seconds(skew)).timestamp().to_string();
            let sig = sign_webhook(&secret, &ts, &body);
            prop_assert_eq!(
                verify_webhook_signature(&[&secret], Some(&ts), Some(&sig), &body, now),
                Ok(())
            );
        }
    }
}

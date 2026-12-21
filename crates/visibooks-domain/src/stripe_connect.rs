//! Pure rules for Stripe Connect onboarding, payment method settings,
//! processor availability, and inbound Stripe Connect webhook signature
//! verification (issue #77). No I/O, no clock, no database.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

/// Default account name created for payment clearing on Stripe Connect onboarding.
pub const DEFAULT_PAYMENT_CLEARING_ACCOUNT_NAME: &str = "Payment Clearing";

/// Default account name created for payment processing fees on Stripe Connect onboarding.
pub const DEFAULT_PROCESSING_FEE_ACCOUNT_NAME: &str = "Payment Processing Fees";

/// Maximum allowed clock skew (in seconds) between Stripe's `t=` timestamp and
/// the receiver's clock, matching Stripe's standard 5-minute tolerance.
pub const STRIPE_WEBHOOK_MAX_SKEW_SECS: i64 = 300;

/// Online payment methods accepted via Stripe Connect Checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptedPaymentMethod {
    Card,
    Ach,
}

impl AcceptedPaymentMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            AcceptedPaymentMethod::Card => "card",
            AcceptedPaymentMethod::Ach => "ach",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "card" => Some(AcceptedPaymentMethod::Card),
            "ach" => Some(AcceptedPaymentMethod::Ach),
            _ => None,
        }
    }

    /// Corresponding Stripe Checkout `payment_method_types` identifier.
    pub fn stripe_checkout_type(self) -> &'static str {
        match self {
            AcceptedPaymentMethod::Card => "card",
            AcceptedPaymentMethod::Ach => "us_bank_account",
        }
    }
}

/// Default accepted payment methods when a company has not customized them.
pub fn default_accepted_payment_methods() -> Vec<AcceptedPaymentMethod> {
    vec![AcceptedPaymentMethod::Card]
}

/// Validates and deduplicates accepted payment methods into canonical order
/// (`["card", "ach"]`). Refuses empty lists and unknown methods.
pub fn parse_accepted_payment_methods(raw: &[String]) -> Result<Vec<AcceptedPaymentMethod>, String> {
    if raw.is_empty() {
        return Err("at least one payment method is required (allowed: card, ach)".into());
    }
    let mut has_card = false;
    let mut has_ach = false;
    for entry in raw {
        match AcceptedPaymentMethod::parse(entry) {
            Some(AcceptedPaymentMethod::Card) => has_card = true,
            Some(AcceptedPaymentMethod::Ach) => has_ach = true,
            None => {
                return Err(format!(
                    "unknown payment method '{entry}'; allowed: card, ach"
                ));
            }
        }
    }
    let mut out = Vec::with_capacity(2);
    if has_card {
        out.push(AcceptedPaymentMethod::Card);
    }
    if has_ach {
        out.push(AcceptedPaymentMethod::Ach);
    }
    Ok(out)
}

/// Sanitizes an imported `accepted_payment_methods` list (e.g. from Rails
/// `books_settings`), returning the canonical non-empty subset and whether any
/// invalid or empty input had to be repaired.
pub fn sanitize_imported_payment_methods(raw: &[String]) -> (Vec<AcceptedPaymentMethod>, bool) {
    let mut has_card = false;
    let mut has_ach = false;
    let mut had_invalid = false;
    for entry in raw {
        match AcceptedPaymentMethod::parse(entry) {
            Some(AcceptedPaymentMethod::Card) => has_card = true,
            Some(AcceptedPaymentMethod::Ach) => has_ach = true,
            None => had_invalid = true,
        }
    }
    let mut out = Vec::with_capacity(2);
    if has_card {
        out.push(AcceptedPaymentMethod::Card);
    }
    if has_ach {
        out.push(AcceptedPaymentMethod::Ach);
    }
    if out.is_empty() {
        return (default_accepted_payment_methods(), true);
    }
    (out, had_invalid)
}

/// Whether Stripe Connect online payments are available for a company.
///
/// Mirrors `PaymentProcessors.for(company).available?`: requires a non-empty
/// connected account ID and `online_payments_enabled = true`.
pub fn is_available(account_id: Option<&str>, online_payments_enabled: bool) -> bool {
    online_payments_enabled && account_id.map(str::trim).is_some_and(|s| !s.is_empty())
}

/// Maps accepted payment methods to Stripe Checkout `payment_method_types`.
pub fn resolve_checkout_payment_method_types(accepted: &[AcceptedPaymentMethod]) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(2);
    if accepted.contains(&AcceptedPaymentMethod::Card) {
        out.push(AcceptedPaymentMethod::Card.stripe_checkout_type());
    }
    if accepted.contains(&AcceptedPaymentMethod::Ach) {
        out.push(AcceptedPaymentMethod::Ach.stripe_checkout_type());
    }
    if out.is_empty() {
        out.push(AcceptedPaymentMethod::Card.stripe_checkout_type());
    }
    out
}

/// Errors when verifying an inbound Stripe Connect webhook's `Stripe-Signature`
/// header.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StripeWebhookVerifyError {
    #[error("missing Stripe-Signature header")]
    MissingSignature,
    #[error("malformed Stripe-Signature header")]
    MalformedSignature,
    #[error("Stripe webhook timestamp is outside the allowed 5-minute tolerance")]
    StaleTimestamp,
    #[error("invalid Stripe webhook signature")]
    InvalidSignature,
}

impl StripeWebhookVerifyError {
    pub fn code(&self) -> &'static str {
        match self {
            StripeWebhookVerifyError::MissingSignature => "missing_stripe_signature",
            StripeWebhookVerifyError::MalformedSignature => "malformed_stripe_signature",
            StripeWebhookVerifyError::StaleTimestamp => "stale_stripe_webhook_timestamp",
            StripeWebhookVerifyError::InvalidSignature => "invalid_stripe_signature",
        }
    }
}

/// Computes the hex `v1` HMAC-SHA256 tag for a Stripe webhook payload.
pub fn compute_stripe_webhook_v1(secret: &[u8], timestamp: &str, raw_body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    hex::encode(mac.finalize().into_bytes())
}

/// Builds a valid `Stripe-Signature` header value (`t=<unix>,v1=<hex>`).
pub fn sign_stripe_webhook(secret: &[u8], timestamp: i64, raw_body: &[u8]) -> String {
    let ts = timestamp.to_string();
    let v1 = compute_stripe_webhook_v1(secret, &ts, raw_body);
    format!("t={ts},v1={v1}")
}

/// Verifies a Stripe `Stripe-Signature` header against one or more signing
/// secrets in constant time.
///
/// Always call this on the raw request body *before* parsing JSON.
pub fn verify_stripe_webhook_signature(
    secrets: &[&[u8]],
    signature_header: Option<&str>,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> Result<(), StripeWebhookVerifyError> {
    let header = signature_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(StripeWebhookVerifyError::MissingSignature)?;

    let mut ts_str: Option<&str> = None;
    let mut v1_sigs: Vec<&str> = Vec::new();

    for part in header.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            return Err(StripeWebhookVerifyError::MalformedSignature);
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "t" => {
                if val.is_empty() {
                    return Err(StripeWebhookVerifyError::MalformedSignature);
                }
                if let Some(prev) = ts_str
                    && prev != val
                {
                    return Err(StripeWebhookVerifyError::MalformedSignature);
                }
                ts_str = Some(val);
            }
            "v1" => {
                if !val.is_empty() {
                    v1_sigs.push(val);
                }
            }
            _ => {
                // Ignore other Stripe signature scheme versions (e.g. v0).
            }
        }
    }

    let ts_raw = ts_str.ok_or(StripeWebhookVerifyError::MalformedSignature)?;
    let ts: i64 = ts_raw
        .parse()
        .map_err(|_| StripeWebhookVerifyError::MalformedSignature)?;
    if v1_sigs.is_empty() {
        return Err(StripeWebhookVerifyError::MalformedSignature);
    }

    let skew = now.timestamp().abs_diff(ts);
    if skew > STRIPE_WEBHOOK_MAX_SKEW_SECS as u64 {
        return Err(StripeWebhookVerifyError::StaleTimestamp);
    }

    // Check every configured secret against every v1 signature without
    // short-circuiting so rotation does not leak which secret matched.
    let mut matched = false;
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        let expected = compute_stripe_webhook_v1(secret, ts_raw, raw_body);
        let expected_bytes = expected.as_bytes();
        for provided in &v1_sigs {
            let provided_lower = provided.to_ascii_lowercase();
            if bool::from(expected_bytes.ct_eq(provided_lower.as_bytes())) {
                matched = true;
            }
        }
    }

    if matched {
        Ok(())
    } else {
        Err(StripeWebhookVerifyError::InvalidSignature)
    }
}

/// Errors when parsing an inbound Stripe webhook JSON envelope.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StripeWebhookParseError {
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("Stripe webhook event id is required")]
    MissingEventId,
    #[error("Stripe webhook event type is required")]
    MissingEventType,
}

impl StripeWebhookParseError {
    pub fn code(&self) -> &'static str {
        match self {
            StripeWebhookParseError::InvalidJson(_) => "invalid_webhook_payload",
            StripeWebhookParseError::MissingEventId => "missing_webhook_event_id",
            StripeWebhookParseError::MissingEventType => "missing_webhook_event_type",
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawStripeWebhookEvent {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    event_type: String,
    #[serde(default)]
    account: Option<String>,
}

/// Validated Stripe Connect webhook event envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeWebhookEvent {
    pub id: String,
    pub event_type: String,
    pub account: Option<String>,
}

/// Parses and validates a raw Stripe Connect webhook JSON payload.
pub fn parse_stripe_webhook_event(raw_body: &[u8]) -> Result<StripeWebhookEvent, StripeWebhookParseError> {
    let raw: RawStripeWebhookEvent =
        serde_json::from_slice(raw_body).map_err(|e| StripeWebhookParseError::InvalidJson(e.to_string()))?;
    let id = raw.id.trim().to_owned();
    if id.is_empty() {
        return Err(StripeWebhookParseError::MissingEventId);
    }
    let event_type = raw.event_type.trim().to_owned();
    if event_type.is_empty() {
        return Err(StripeWebhookParseError::MissingEventType);
    }
    let account = raw
        .account
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(StripeWebhookEvent {
        id,
        event_type,
        account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    #[test]
    fn payment_methods_parse_validate_and_canonicalize() {
        assert_eq!(default_accepted_payment_methods(), vec![AcceptedPaymentMethod::Card]);
        assert_eq!(
            parse_accepted_payment_methods(&["ach".into(), "card".into(), "ach".into()]).unwrap(),
            vec![AcceptedPaymentMethod::Card, AcceptedPaymentMethod::Ach]
        );
        assert_eq!(
            parse_accepted_payment_methods(&["ACH".into()]).unwrap(),
            vec![AcceptedPaymentMethod::Ach]
        );
        assert!(parse_accepted_payment_methods(&[]).is_err());
        assert!(parse_accepted_payment_methods(&["wire".into()]).is_err());
        assert!(parse_accepted_payment_methods(&["card".into(), "crypto".into()]).is_err());
    }

    #[test]
    fn sanitize_imported_payment_methods_repairs_invalid_or_empty() {
        assert_eq!(
            sanitize_imported_payment_methods(&["ach".into(), "card".into()]),
            (vec![AcceptedPaymentMethod::Card, AcceptedPaymentMethod::Ach], false)
        );
        assert_eq!(
            sanitize_imported_payment_methods(&["ach".into(), "bogus".into()]),
            (vec![AcceptedPaymentMethod::Ach], true)
        );
        assert_eq!(
            sanitize_imported_payment_methods(&[]),
            (vec![AcceptedPaymentMethod::Card], true)
        );
        assert_eq!(
            sanitize_imported_payment_methods(&["bogus".into()]),
            (vec![AcceptedPaymentMethod::Card], true)
        );
    }

    #[test]
    fn availability_and_checkout_types() {
        assert!(!is_available(None, false));
        assert!(!is_available(None, true));
        assert!(!is_available(Some("   "), true));
        assert!(!is_available(Some("acct_test_1"), false));
        assert!(is_available(Some("acct_test_1"), true));

        assert_eq!(
            resolve_checkout_payment_method_types(&[AcceptedPaymentMethod::Card]),
            vec!["card"]
        );
        assert_eq!(
            resolve_checkout_payment_method_types(&[AcceptedPaymentMethod::Ach]),
            vec!["us_bank_account"]
        );
        assert_eq!(
            resolve_checkout_payment_method_types(&[AcceptedPaymentMethod::Ach, AcceptedPaymentMethod::Card]),
            vec!["card", "us_bank_account"]
        );
        assert_eq!(resolve_checkout_payment_method_types(&[]), vec!["card"]);
    }

    #[test]
    fn webhook_signature_verifies_valid_rotated_and_rejects_bad() {
        let now = Utc.with_ymd_and_hms(2026, 12, 21, 18, 0, 0).unwrap();
        let body = br#"{"id":"evt_test_1","type":"account.application.deauthorized","account":"acct_test_1"}"#;
        let primary = b"whsec_test_primary_fake";
        let previous = b"whsec_test_previous_fake";

        let header = sign_stripe_webhook(primary, now.timestamp(), body);
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some(&header), body, now),
            Ok(())
        );

        // Multiple v1 entries + v0 entry (Stripe rotation format).
        let prev_v1 = compute_stripe_webhook_v1(previous, &now.timestamp().to_string(), body);
        let multi_header = format!("t={},v0=deadbeef,v1=0000,v1={prev_v1}", now.timestamp());
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice(), previous.as_slice()], Some(&multi_header), body, now),
            Ok(())
        );

        // Missing header.
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], None, body, now),
            Err(StripeWebhookVerifyError::MissingSignature)
        );

        // Malformed header.
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some("not-a-header"), body, now),
            Err(StripeWebhookVerifyError::MalformedSignature)
        );
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some("t=12345"), body, now),
            Err(StripeWebhookVerifyError::MalformedSignature)
        );

        // Stale timestamp (> 300s skew in either direction).
        let old_hdr = sign_stripe_webhook(primary, now.timestamp() - 301, body);
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some(&old_hdr), body, now),
            Err(StripeWebhookVerifyError::StaleTimestamp)
        );
        let future_hdr = sign_stripe_webhook(primary, now.timestamp() + 301, body);
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some(&future_hdr), body, now),
            Err(StripeWebhookVerifyError::StaleTimestamp)
        );

        // Tampered body.
        let tampered = br#"{"id":"evt_test_1","type":"account.application.deauthorized","account":"acct_other"}"#;
        assert_eq!(
            verify_stripe_webhook_signature(&[primary.as_slice()], Some(&header), tampered, now),
            Err(StripeWebhookVerifyError::InvalidSignature)
        );

        // Wrong secret.
        assert_eq!(
            verify_stripe_webhook_signature(&[b"whsec_wrong_fake".as_slice()], Some(&header), body, now),
            Err(StripeWebhookVerifyError::InvalidSignature)
        );
    }

    #[test]
    fn webhook_event_parsing_validates_required_fields() {
        let ev = parse_stripe_webhook_event(
            br#"{"id":"evt_1","type":"account.application.deauthorized","account":"acct_123","data":{"object":{}}}"#,
        )
        .unwrap();
        assert_eq!(ev.id, "evt_1");
        assert_eq!(ev.event_type, "account.application.deauthorized");
        assert_eq!(ev.account.as_deref(), Some("acct_123"));

        assert!(matches!(
            parse_stripe_webhook_event(b"not json"),
            Err(StripeWebhookParseError::InvalidJson(_))
        ));
        assert_eq!(
            parse_stripe_webhook_event(br#"{"type":"account.application.deauthorized"}"#),
            Err(StripeWebhookParseError::MissingEventId)
        );
        assert_eq!(
            parse_stripe_webhook_event(br#"{"id":"evt_1"}"#),
            Err(StripeWebhookParseError::MissingEventType)
        );
    }

    proptest! {
        #[test]
        fn accepted_payment_methods_parse_is_idempotent(
            raw in prop::collection::vec(
                prop_oneof![Just("card".to_string()), Just("ach".to_string())],
                1..8
            )
        ) {
            let parsed = parse_accepted_payment_methods(&raw).unwrap();
            prop_assert!(!parsed.is_empty());
            prop_assert!(parsed.len() <= 2);
            let again: Vec<String> = parsed.iter().map(|m| m.as_str().to_owned()).collect();
            prop_assert_eq!(parse_accepted_payment_methods(&again).unwrap(), parsed);
        }

        #[test]
        fn stripe_webhook_sign_and_verify_round_trips(
            secret in prop::collection::vec(any::<u8>(), 1..64),
            body in prop::collection::vec(any::<u8>(), 0..256),
            skew in -STRIPE_WEBHOOK_MAX_SKEW_SECS..=STRIPE_WEBHOOK_MAX_SKEW_SECS,
        ) {
            let now = Utc.with_ymd_and_hms(2026, 12, 21, 18, 0, 0).unwrap();
            let header = sign_stripe_webhook(&secret, now.timestamp() + skew, &body);
            prop_assert_eq!(
                verify_stripe_webhook_signature(&[secret.as_slice()], Some(&header), &body, now),
                Ok(())
            );
        }
    }
}

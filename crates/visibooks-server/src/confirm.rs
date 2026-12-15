//! Confirm tokens for `Confirmed` commands. A preview returns a token bound to
//! the company, the command and the exact input; commit must quote it, and
//! each token commits once (`used_confirm_tokens`).

use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// How long a preview's token stays good.
pub const TTL_MINUTES: i64 = 15;

#[derive(Clone)]
pub struct ConfirmKey(Vec<u8>);

impl ConfirmKey {
    pub fn new(secret: &[u8]) -> Self {
        assert!(secret.len() >= 32, "confirm key must be at least 32 bytes");
        Self(secret.to_vec())
    }

    pub fn random() -> Self {
        let mut k = vec![0u8; 32];
        getrandom::fill(&mut k).expect("random bytes");
        Self(k)
    }

    /// Derives a 32-byte domain-separated subkey using HMAC-SHA256.
    pub fn derive_subkey(&self, purpose: &[u8]) -> [u8; 32] {
        let mut m = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        m.update(purpose);
        m.finalize().into_bytes().into()
    }

    fn mac(&self, company: Uuid, command: &str, input: &serde_json::Value, expires: i64) -> String {
        let mut m = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        m.update(company.as_bytes());
        m.update(command.as_bytes());
        m.update(&[0]);
        // serde_json serializes objects with sorted keys (no preserve_order),
        // so equal inputs give equal bytes.
        m.update(serde_json::to_string(input).expect("json").as_bytes());
        m.update(&expires.to_be_bytes());
        hex::encode(m.finalize().into_bytes())
    }

    pub fn issue(&self, company: Uuid, command: &str, input: &serde_json::Value, now: DateTime<Utc>) -> String {
        let expires = (now + Duration::minutes(TTL_MINUTES)).timestamp();
        format!("{expires}.{}", self.mac(company, command, input, expires))
    }

    /// Checks a token; on success returns its hash, to record it as used.
    pub fn check(
        &self,
        token: &str,
        company: Uuid,
        command: &str,
        input: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, String> {
        let (exp, mac) = token.split_once('.').ok_or("malformed confirm_token")?;
        let expires: i64 = exp.parse().map_err(|_| "malformed confirm_token")?;
        if now.timestamp() > expires {
            return Err("confirm_token expired. Preview again.".into());
        }
        let want = self.mac(company, command, input, expires);
        if !bool::from(subtle::ConstantTimeEq::ct_eq(want.as_bytes(), mac.as_bytes())) {
            return Err("confirm_token doesn't match this command and input. Preview again.".into());
        }
        Ok(Sha256::digest(token.as_bytes()).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn tokens_bind_to_company_command_input_and_time() {
        let k = ConfirmKey::new(&[1u8; 32]);
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let c = Uuid::from_u128(1);
        let input = json!({ "a": 1, "b": [1, 2] });
        let t = k.issue(c, "period.close", &input, now);
        assert!(k.check(&t, c, "period.close", &input, now).is_ok());
        assert!(k.check(&t, Uuid::from_u128(2), "period.close", &input, now).is_err());
        assert!(k.check(&t, c, "period.reopen", &input, now).is_err());
        assert!(
            k.check(&t, c, "period.close", &json!({ "a": 2, "b": [1, 2] }), now)
                .is_err()
        );
        assert!(
            k.check(&t, c, "period.close", &input, now + Duration::minutes(TTL_MINUTES + 1))
                .is_err()
        );
        // Key order doesn't matter.
        assert!(
            k.check(&t, c, "period.close", &json!({ "b": [1, 2], "a": 1 }), now)
                .is_ok()
        );
    }
}

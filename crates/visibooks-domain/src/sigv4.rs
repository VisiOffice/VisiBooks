//! Pure AWS Signature Version 4 (SigV4) request signing.
//!
//! Used by the AWS SES v2 `SendEmail` transport (`POST /v2/email/outbound-emails`)
//! so VisiBooks does not need the multi-hundred-crate AWS SDK to sign one HTTP
//! endpoint. No I/O, no clock: the caller passes the UTC timestamp explicitly.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Credentials used to sign one AWS SigV4 request.
pub struct SigV4Credentials<'a> {
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
    pub session_token: Option<&'a str>,
    pub region: &'a str,
    pub service: &'a str,
}

/// Headers produced by [`sign_request`] to attach to the outgoing HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub amz_date: String,
    pub content_sha256: String,
    pub authorization: String,
    pub session_token: Option<String>,
}

/// Computes the AWS Signature Version 4 headers (`x-amz-date`,
/// `x-amz-content-sha256`, `authorization`, and optional `x-amz-security-token`)
/// for an HTTP request.
///
/// `host` must match the HTTP `Host` header (including `:port` if non-default).
/// `canonical_uri` is the absolute path (e.g. `"/v2/email/outbound-emails"`).
/// `canonical_query` is the sorted query string (empty `""` for SES v2 SendEmail).
/// `content_type` is the `content-type` header value (e.g. `"application/json"`).
pub fn sign_request(
    creds: &SigV4Credentials<'_>,
    method: &str,
    host: &str,
    canonical_uri: &str,
    canonical_query: &str,
    content_type: &str,
    payload: &[u8],
    now: DateTime<Utc>,
) -> SignedHeaders {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let content_sha256 = hex::encode(Sha256::digest(payload));

    // Canonical headers MUST be sorted by lowercase header name.
    let mut header_pairs: Vec<(&str, &str)> = vec![
        ("content-type", content_type.trim()),
        ("host", host.trim()),
        ("x-amz-content-sha256", content_sha256.as_str()),
        ("x-amz-date", amz_date.as_str()),
    ];
    if let Some(token) = creds.session_token.filter(|t| !t.is_empty()) {
        header_pairs.push(("x-amz-security-token", token.trim()));
    }
    header_pairs.sort_by_key(|(k, _)| *k);

    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(header_pairs.len());
    for (k, v) in &header_pairs {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(*k);
    }
    let signed_headers = signed_header_names.join(";");

    let encoded_uri = uri_encode_path(canonical_uri);
    let canonical_request = format!(
        "{method}\n{encoded_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{content_sha256}"
    );
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{}/{}/aws4_request", creds.region, creds.service);
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_secret = format!("AWS4{}", creds.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, creds.region.as_bytes());
    let k_service = hmac_sha256(&k_region, creds.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );

    SignedHeaders {
        amz_date,
        content_sha256,
        authorization,
        session_token: creds.session_token.filter(|t| !t.is_empty()).map(str::to_owned),
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn uri_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn signs_sesv2_post_request_deterministically() {
        let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 30, 0).unwrap();
        let body = br#"{"Content":{"Raw":{"Data":"SGVsbG8="}}}"#;
        let creds = SigV4Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            session_token: None,
            region: "us-east-1",
            service: "ses",
        };
        let signed = sign_request(
            &creds,
            "POST",
            "email.us-east-1.amazonaws.com",
            "/v2/email/outbound-emails",
            "",
            "application/json",
            body,
            now,
        );
        assert_eq!(signed.amz_date, "20260315T123000Z");
        assert_eq!(signed.content_sha256, hex::encode(Sha256::digest(body)));
        assert!(signed.authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260315/us-east-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        let sig = signed.authorization.rsplit("Signature=").next().unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.bytes().all(|b| b.is_ascii_hexdigit()));

        // Adding a session token includes x-amz-security-token in SignedHeaders and changes the signature.
        let creds_with_token = SigV4Credentials {
            session_token: Some("session-token-123"),
            ..creds
        };
        let signed_with_token = sign_request(
            &creds_with_token,
            "POST",
            "email.us-east-1.amazonaws.com",
            "/v2/email/outbound-emails",
            "",
            "application/json",
            body,
            now,
        );
        assert!(signed_with_token.authorization.contains("x-amz-security-token"));
        assert_ne!(signed.authorization, signed_with_token.authorization);
        assert_eq!(signed_with_token.session_token.as_deref(), Some("session-token-123"));
    }

    /// Verifies our HMAC/key derivation against the official AWS SigV4
    /// documentation test vector (IAM `GET /?Action=ListUsers&Version=2010-05-08`).
    #[test]
    fn matches_aws_official_sigv4_key_derivation_vector() {
        let k_date = hmac_sha256(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20150830");
        let k_region = hmac_sha256(&k_date, b"us-east-1");
        let k_service = hmac_sha256(&k_region, b"iam");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        assert_eq!(
            hex::encode(k_signing),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
    }
}

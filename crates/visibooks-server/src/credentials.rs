//! Authenticated encryption at rest for bank connection credentials.
//!
//! Uses XChaCha20-Poly1305 (24-byte random nonce per encryption) with a 32-byte
//! key derived from [`crate::confirm::ConfirmKey::derive_subkey`] using the
//! domain label `b"visibooks-connection-credentials-v1"`. Every ciphertext
//! binds `(company_id, connection_id)` as associated data so encrypted blobs
//! cannot be transplanted across companies or connections.

use std::fmt;

use anyhow::{Context, bail};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use uuid::Uuid;
use visibooks_domain::connection::ProviderCredentials;

/// Purpose label passed to `ConfirmKey::derive_subkey`.
pub const CREDENTIALS_KEY_PURPOSE: &[u8] = b"visibooks-connection-credentials-v1";

const FORMAT_VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
const HEADER_LEN: usize = 1 + NONCE_LEN;
const AAD_PREFIX: &[u8] = b"visibooks-connection-credentials-v1\0";

#[derive(Clone)]
pub struct CredentialCipher {
    key: [u8; 32],
}

impl fmt::Debug for CredentialCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CredentialCipher([REDACTED])")
    }
}

impl CredentialCipher {
    pub fn from_subkey(key: [u8; 32]) -> Self {
        Self { key }
    }

    fn aad(company_id: Uuid, connection_id: Uuid) -> Vec<u8> {
        let mut out = Vec::with_capacity(AAD_PREFIX.len() + 32);
        out.extend_from_slice(AAD_PREFIX);
        out.extend_from_slice(company_id.as_bytes());
        out.extend_from_slice(connection_id.as_bytes());
        out
    }

    pub fn encrypt(
        &self,
        company_id: Uuid,
        connection_id: Uuid,
        creds: &ProviderCredentials,
    ) -> anyhow::Result<Vec<u8>> {
        let plaintext = serde_json::to_vec(creds).context("serialize credentials")?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|e| anyhow::anyhow!("generate credential nonce: {e}"))?;
        let nonce = XNonce::from_slice(&nonce_bytes);
        let aad = Self::aad(company_id, connection_id);

        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("encrypt credentials failed"))?;

        let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
        out.push(FORMAT_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    pub fn decrypt(&self, company_id: Uuid, connection_id: Uuid, blob: &[u8]) -> anyhow::Result<ProviderCredentials> {
        if blob.len() <= HEADER_LEN {
            bail!("malformed credential ciphertext");
        }
        if blob[0] != FORMAT_VERSION {
            bail!("unsupported credential ciphertext version {}", blob[0]);
        }
        let nonce = XNonce::from_slice(&blob[1..HEADER_LEN]);
        let ciphertext = &blob[HEADER_LEN..];
        let aad = Self::aad(company_id, connection_id);

        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let plaintext = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("failed to decrypt connection credentials"))?;

        serde_json::from_slice(&plaintext).context("deserialize decrypted credentials")
    }

    /// Derives a domain-separated 32-byte HMAC-SHA256 subkey for feature-scoped
    /// signed tokens (e.g. feed overlap preview tokens).
    pub fn derive_purpose_key(&self, purpose: &[u8]) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key).expect("hmac key");
        mac.update(purpose);
        mac.finalize().into_bytes().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confirm::ConfirmKey;
    use visibooks_domain::connection::MercuryCredentials;

    #[test]
    fn round_trip_and_binds_company_and_connection() {
        let confirm = ConfirmKey::new(&[9u8; 32]);
        let cipher = CredentialCipher::from_subkey(confirm.derive_subkey(CREDENTIALS_KEY_PURPOSE));
        let company_a = Uuid::from_u128(1);
        let company_b = Uuid::from_u128(2);
        let conn_1 = Uuid::from_u128(10);
        let conn_2 = Uuid::from_u128(20);

        let creds = ProviderCredentials::Mercury(MercuryCredentials {
            api_key: "fake-mercury-secret".into(),
            base_url: Some("https://sandbox.example.test".into()),
            webhook_id: Some("wh_fake_1".into()),
            webhook_secret: Some("fake-wh-secret".into()),
        });

        let blob1 = cipher.encrypt(company_a, conn_1, &creds).unwrap();
        let blob2 = cipher.encrypt(company_a, conn_1, &creds).unwrap();

        // Fresh random nonce every time; plaintext never appears in ciphertext.
        assert_ne!(blob1, blob2);
        assert!(
            !blob1
                .windows("fake-mercury-secret".len())
                .any(|w| w == b"fake-mercury-secret")
        );

        let decoded = cipher.decrypt(company_a, conn_1, &blob1).unwrap();
        assert_eq!(decoded, creds);

        // Wrong company, wrong connection, wrong key, or tampered bytes fail decryption.
        assert!(cipher.decrypt(company_b, conn_1, &blob1).is_err());
        assert!(cipher.decrypt(company_a, conn_2, &blob1).is_err());

        let other = CredentialCipher::from_subkey([42u8; 32]);
        assert!(other.decrypt(company_a, conn_1, &blob1).is_err());

        let mut tampered = blob1.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(cipher.decrypt(company_a, conn_1, &tampered).is_err());

        // Debug redacts key.
        assert_eq!(format!("{cipher:?}"), "CredentialCipher([REDACTED])");
    }
}

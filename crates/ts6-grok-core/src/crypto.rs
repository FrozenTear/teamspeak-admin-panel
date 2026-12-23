//! AES-256-GCM encryption at rest for webhook secrets.
//!
//! Envelope: `grokenc:<nonce-hex>:<ct-and-tag-hex>`.
//! The master key is never logged, never included in `Debug`, and never
//! returned from any API.

use aes_gcm::aead::{Aead as AeadTrait, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rand::RngCore;
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use crate::error::CryptoError;

const STORAGE_PREFIX: &str = "grokenc:";
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// AES-256-GCM cipher derived from a host master key.
pub struct BindingCipher {
    cipher: Aes256Gcm,
}

impl BindingCipher {
    /// Build from a raw 32-byte master key.
    pub fn from_master_key(key: [u8; KEY_LEN]) -> Self {
        let key = Key::<Aes256Gcm>::from_slice(&key);
        Self {
            cipher: Aes256Gcm::new(key),
        }
    }

    /// Derive a 32-byte key from env/config material.
    ///
    /// - 64 hex chars decode to the raw key.
    /// - Any other non-empty string is hashed with SHA-256.
    /// - Empty input is rejected.
    pub fn from_config_material(material: &str) -> Result<Self, CryptoError> {
        let trimmed = material.trim();
        if trimmed.is_empty() {
            return Err(CryptoError::BadMasterKey);
        }
        let mut key = [0u8; KEY_LEN];
        if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            let decoded = hex::decode(trimmed).map_err(|_| CryptoError::BadMasterKey)?;
            if decoded.len() != KEY_LEN {
                return Err(CryptoError::BadMasterKey);
            }
            key.copy_from_slice(&decoded);
        } else {
            let digest = Sha256::digest(trimmed.as_bytes());
            key.copy_from_slice(&digest);
        }
        let cipher = Self::from_master_key(key);
        key.zeroize();
        Ok(cipher)
    }

    /// Encrypt `plaintext` to a `grokenc:` envelope. Fresh nonce per call.
    pub fn seal(&self, plaintext: &str) -> Result<String, CryptoError> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let sealed = self
            .cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|_| CryptoError::Encrypt)?;
        Ok(format!(
            "{STORAGE_PREFIX}{}:{}",
            hex::encode(nonce_bytes),
            hex::encode(sealed)
        ))
    }

    /// Decrypt a `grokenc:` envelope. Tampered ciphertext fails closed.
    pub fn open(&self, stored: &str) -> Result<String, CryptoError> {
        let rest = stored
            .strip_prefix(STORAGE_PREFIX)
            .ok_or(CryptoError::BadEnvelope)?;
        let (nonce_hex, ct_hex) = rest.split_once(':').ok_or(CryptoError::BadEnvelope)?;
        let nonce_bytes = hex::decode(nonce_hex).map_err(|_| CryptoError::BadEnvelope)?;
        let sealed = hex::decode(ct_hex).map_err(|_| CryptoError::BadEnvelope)?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err(CryptoError::BadEnvelope);
        }
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = self
            .cipher
            .decrypt(nonce, sealed.as_ref())
            .map_err(|_| CryptoError::Decrypt)?;
        String::from_utf8(plaintext).map_err(|_| CryptoError::Decrypt)
    }
}

/// SHA-256 hex digest. Used to store pairing nonces without keeping the
/// raw credential at rest.
pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher() -> BindingCipher {
        BindingCipher::from_master_key([7u8; 32])
    }

    #[test]
    fn round_trip_preserves_plaintext() {
        let c = cipher();
        let sealed = c.seal("webhook-hmac-material").unwrap();
        assert!(sealed.starts_with(STORAGE_PREFIX));
        assert_eq!(c.open(&sealed).unwrap(), "webhook-hmac-material");
    }

    #[test]
    fn distinct_seals_use_distinct_nonces() {
        let c = cipher();
        let a = c.seal("same").unwrap();
        let b = c.seal("same").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let c = cipher();
        let sealed = c.seal("important").unwrap();
        let (prefix, rest) = sealed.split_once(':').unwrap();
        let (nonce, ct) = rest.split_once(':').unwrap();
        let mut bytes = hex::decode(ct).unwrap();
        bytes[0] ^= 0xff;
        let tampered = format!("{prefix}:{nonce}:{}", hex::encode(bytes));
        assert_eq!(c.open(&tampered), Err(CryptoError::Decrypt));
    }

    #[test]
    fn wrong_key_is_rejected() {
        let writer = BindingCipher::from_master_key([7u8; 32]);
        let reader = BindingCipher::from_master_key([8u8; 32]);
        let sealed = writer.seal("important").unwrap();
        assert_eq!(reader.open(&sealed), Err(CryptoError::Decrypt));
    }

    #[test]
    fn malformed_envelope_is_rejected() {
        let c = cipher();
        assert_eq!(c.open("plaintext"), Err(CryptoError::BadEnvelope));
        assert_eq!(c.open("grokenc:zz"), Err(CryptoError::BadEnvelope));
    }

    #[test]
    fn empty_master_key_is_rejected() {
        assert!(matches!(
            BindingCipher::from_config_material("  "),
            Err(CryptoError::BadMasterKey)
        ));
    }

    #[test]
    fn hex_master_key_round_trips() {
        let hex_key = "11".repeat(32);
        let c = BindingCipher::from_config_material(&hex_key).unwrap();
        let sealed = c.seal("abc").unwrap();
        assert_eq!(c.open(&sealed).unwrap(), "abc");
    }
}

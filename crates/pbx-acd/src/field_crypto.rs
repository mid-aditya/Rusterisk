//! AES-256-GCM field encryption for sensitive persisted fields.
//!
//! Values are stored as `enc:v1:<base64(nonce || ciphertext+tag)>`. The 32-byte
//! key is derived from a configured secret with SHA-256; the field name is used
//! as associated data so ciphertext cannot be moved between fields.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use thiserror::Error;

const PREFIX: &str = "enc:v1:";
const TAG_LEN: usize = 16;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FieldCryptoError {
    #[error("invalid field encryption key: {0}")]
    InvalidKey(String),
    #[error("invalid encrypted field format")]
    InvalidFormat,
    #[error("field decryption failed")]
    DecryptionFailed,
    #[error("random generation failed: {0}")]
    Random(String),
    #[error("decrypted field is not valid UTF-8: {0}")]
    Utf8(String),
}

pub struct FieldCipher {
    key: LessSafeKey,
}

impl FieldCipher {
    pub fn from_secret(secret: &str) -> Result<Self, FieldCryptoError> {
        if secret.trim().is_empty() {
            return Err(FieldCryptoError::InvalidKey("empty key".to_string()));
        }
        let digest = Sha256::digest(secret.as_bytes());
        let unbound = UnboundKey::new(&AES_256_GCM, digest.as_slice())
            .map_err(|error| FieldCryptoError::InvalidKey(error.to_string()))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    pub fn encrypt(&self, field: &str, plaintext: &str) -> Result<String, FieldCryptoError> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|_| FieldCryptoError::Random("nonce".to_string()))?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = plaintext.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::from(field.as_bytes()), &mut in_out)
            .map_err(|_| FieldCryptoError::DecryptionFailed)?;
        let mut blob = Vec::with_capacity(NONCE_LEN + in_out.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&in_out);
        Ok(format!("{PREFIX}{}", STANDARD.encode(blob)))
    }

    pub fn decrypt(&self, field: &str, value: &str) -> Result<String, FieldCryptoError> {
        let Some(encoded) = value.strip_prefix(PREFIX) else {
            return Ok(value.to_string());
        };
        let blob = STANDARD
            .decode(encoded)
            .map_err(|_| FieldCryptoError::InvalidFormat)?;
        if blob.len() < NONCE_LEN + TAG_LEN {
            return Err(FieldCryptoError::InvalidFormat);
        }
        let nonce_bytes: [u8; NONCE_LEN] = blob[..NONCE_LEN]
            .try_into()
            .map_err(|_| FieldCryptoError::InvalidFormat)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = blob[NONCE_LEN..].to_vec();
        let plaintext = self
            .key
            .open_in_place(nonce, Aad::from(field.as_bytes()), &mut in_out)
            .map_err(|_| FieldCryptoError::DecryptionFailed)?;
        String::from_utf8(plaintext.to_vec())
            .map_err(|error| FieldCryptoError::Utf8(error.to_string()))
    }

    pub fn is_encrypted(value: &str) -> bool {
        value.starts_with(PREFIX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypts_and_decrypts_with_field_binding() {
        let cipher = FieldCipher::from_secret("field-key").expect("cipher");
        let encrypted = cipher.encrypt("cdr.from", "alice").expect("encrypt");
        assert!(encrypted.starts_with("enc:v1:"));
        assert!(FieldCipher::is_encrypted(&encrypted));
        assert!(!encrypted.contains("alice"));
        assert_eq!(
            cipher.decrypt("cdr.from", &encrypted).expect("decrypt"),
            "alice"
        );
        assert_eq!(
            cipher
                .decrypt("cdr.from", "plaintext-legacy")
                .expect("legacy"),
            "plaintext-legacy"
        );
        let second = cipher.encrypt("cdr.from", "alice").expect("encrypt 2");
        assert_ne!(encrypted, second, "random nonce per value");
        assert_eq!(
            cipher.decrypt("cdr.from", &second).expect("decrypt 2"),
            "alice"
        );
    }

    #[test]
    fn rejects_wrong_field_wrong_key_and_malformed_values() {
        let cipher = FieldCipher::from_secret("field-key").expect("cipher");
        let other = FieldCipher::from_secret("other-key").expect("other cipher");
        let encrypted = cipher
            .encrypt("transcript.text", "secret")
            .expect("encrypt");
        assert_eq!(
            cipher.decrypt("transcript.other", &encrypted),
            Err(FieldCryptoError::DecryptionFailed)
        );
        assert_eq!(
            other.decrypt("transcript.text", &encrypted),
            Err(FieldCryptoError::DecryptionFailed)
        );
        assert_eq!(
            cipher.decrypt("transcript.text", "enc:v1:not-base64!!"),
            Err(FieldCryptoError::InvalidFormat)
        );
        assert_eq!(
            FieldCipher::from_secret("  ").err(),
            Some(FieldCryptoError::InvalidKey("empty key".to_string()))
        );
    }
}

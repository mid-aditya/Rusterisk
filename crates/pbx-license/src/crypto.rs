//! Offline Ed25519 signing and verification for license tokens.
//!
//! Token format: `RSK1.<base64url(payload json)>.<base64url(signature)>` where
//! the signature covers `RSK1.<base64url(payload json)>`. Verification only
//! needs the vendor public key, so licenses work without any network access.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use thiserror::Error;

use crate::claims::LicenseClaims;

pub const TOKEN_PREFIX: &str = "RSK1";
pub const SEED_LEN: usize = 32;
pub const PUBLIC_KEY_LEN: usize = 32;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LicenseError {
    #[error("invalid license token format")]
    InvalidFormat,
    #[error("invalid license signature")]
    InvalidSignature,
    #[error("invalid license public key: {0}")]
    InvalidPublicKey(String),
    #[error("invalid license signing key: {0}")]
    InvalidSigningKey(String),
    #[error("invalid license payload: {0}")]
    InvalidPayload(String),
    #[error("license key generation failed: {0}")]
    Keygen(String),
    #[error("license state file error: {0}")]
    Io(String),
}

pub struct LicenseKeypair {
    seed: [u8; SEED_LEN],
    public_key: [u8; PUBLIC_KEY_LEN],
}

impl LicenseKeypair {
    pub fn generate() -> Result<Self, LicenseError> {
        let rng = SystemRandom::new();
        let mut seed = [0u8; SEED_LEN];
        rng.fill(&mut seed)
            .map_err(|_| LicenseError::Keygen("random source failed".to_string()))?;
        Self::from_seed(&seed)
    }

    pub fn from_seed(seed: &[u8]) -> Result<Self, LicenseError> {
        let seed: [u8; SEED_LEN] = seed.try_into().map_err(|_| {
            LicenseError::InvalidSigningKey(format!(
                "seed must be {SEED_LEN} bytes, got {}",
                seed.len()
            ))
        })?;
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed)
            .map_err(|error| LicenseError::InvalidSigningKey(error.to_string()))?;
        let public_key: [u8; PUBLIC_KEY_LEN] =
            pair.public_key().as_ref().try_into().map_err(|_| {
                LicenseError::InvalidSigningKey("unexpected public key length".to_string())
            })?;
        Ok(Self { seed, public_key })
    }

    pub fn from_seed_hex(seed_hex: &str) -> Result<Self, LicenseError> {
        let seed = hex::decode(seed_hex.trim())
            .map_err(|error| LicenseError::InvalidSigningKey(format!("invalid hex: {error}")))?;
        Self::from_seed(&seed)
    }

    pub fn seed_hex(&self) -> String {
        hex::encode(self.seed)
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key)
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        &self.public_key
    }

    pub fn sign(&self, claims: &LicenseClaims) -> Result<String, LicenseError> {
        sign_token(claims, &self.seed)
    }
}

pub fn sign_token(claims: &LicenseClaims, seed: &[u8]) -> Result<String, LicenseError> {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|_| LicenseError::InvalidSigningKey(format!("seed must be {SEED_LEN} bytes")))?;
    let payload = serde_json::to_vec(claims)
        .map_err(|error| LicenseError::InvalidPayload(error.to_string()))?;
    let encoded = URL_SAFE_NO_PAD.encode(payload);
    let signing_input = format!("{TOKEN_PREFIX}.{encoded}");
    let signature = pair.sign(signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

pub fn verify_token(token: &str, public_key: &[u8]) -> Result<LicenseClaims, LicenseError> {
    if public_key.len() != PUBLIC_KEY_LEN {
        return Err(LicenseError::InvalidPublicKey(format!(
            "expected {PUBLIC_KEY_LEN} bytes, got {}",
            public_key.len()
        )));
    }
    let token = token.trim();
    let mut parts = token.split('.');
    let prefix = parts.next().ok_or(LicenseError::InvalidFormat)?;
    let payload = parts.next().ok_or(LicenseError::InvalidFormat)?;
    let signature = parts.next().ok_or(LicenseError::InvalidFormat)?;
    if parts.next().is_some()
        || prefix != TOKEN_PREFIX
        || payload.is_empty()
        || signature.is_empty()
    {
        return Err(LicenseError::InvalidFormat);
    }
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| LicenseError::InvalidFormat)?;
    let signature_bytes = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| LicenseError::InvalidFormat)?;
    let signing_input = format!("{TOKEN_PREFIX}.{payload}");
    let verifier = UnparsedPublicKey::new(&ED25519, public_key);
    verifier
        .verify(signing_input.as_bytes(), &signature_bytes)
        .map_err(|_| LicenseError::InvalidSignature)?;
    serde_json::from_slice(&payload_bytes)
        .map_err(|error| LicenseError::InvalidPayload(error.to_string()))
}

pub fn parse_public_key_hex(public_key_hex: &str) -> Result<Vec<u8>, LicenseError> {
    let bytes = hex::decode(public_key_hex.trim())
        .map_err(|error| LicenseError::InvalidPublicKey(format!("invalid hex: {error}")))?;
    if bytes.len() != PUBLIC_KEY_LEN {
        return Err(LicenseError::InvalidPublicKey(format!(
            "expected {PUBLIC_KEY_LEN} bytes, got {}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claims::LicenseLimits;

    fn sample_claims() -> LicenseClaims {
        let mut claims = LicenseClaims::new("lic-1", "Acme", 1_700_000_000, Some(1_800_000_000));
        claims.edition = "pro".to_string();
        claims.features = vec!["ai".to_string(), "call_recording".to_string()];
        claims.limits = LicenseLimits {
            max_concurrent_calls: Some(50),
            max_endpoints: Some(100),
            max_tenants: None,
        };
        claims
    }

    #[test]
    fn signs_and_verifies_roundtrip() {
        let keypair = LicenseKeypair::generate().expect("keygen");
        let claims = sample_claims();
        let token = keypair.sign(&claims).expect("sign");
        assert!(token.starts_with("RSK1."));
        let verified = verify_token(&token, keypair.public_key_bytes()).expect("verify");
        assert_eq!(verified, claims);
    }

    #[test]
    fn rejects_tampered_payload_signature_or_wrong_key() {
        let keypair = LicenseKeypair::from_seed_hex(&keypair_seed()).expect("keypair");
        let token = keypair.sign(&sample_claims()).expect("sign");

        let mut parts: Vec<&str> = token.split('.').collect();
        let tampered_payload = URL_SAFE_NO_PAD.encode(b"{\"license_id\":\"evil\"}");
        let tampered = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);
        assert_eq!(
            verify_token(&tampered, keypair.public_key_bytes()),
            Err(LicenseError::InvalidSignature)
        );

        parts[2] = "AAAA";
        let tampered_sig = parts.join(".");
        assert!(verify_token(&tampered_sig, keypair.public_key_bytes()).is_err());

        let other = LicenseKeypair::generate().expect("other keypair");
        assert_eq!(
            verify_token(&token, other.public_key_bytes()),
            Err(LicenseError::InvalidSignature)
        );
        assert_eq!(
            verify_token("bogus", keypair.public_key_bytes()),
            Err(LicenseError::InvalidFormat)
        );
    }

    #[test]
    fn rejects_invalid_keys_and_payloads() {
        assert!(matches!(
            LicenseKeypair::from_seed_hex("abcd"),
            Err(LicenseError::InvalidSigningKey(_))
        ));
        assert!(matches!(
            parse_public_key_hex("abcd"),
            Err(LicenseError::InvalidPublicKey(_))
        ));
        let keypair = LicenseKeypair::from_seed_hex(&keypair_seed()).expect("keypair");
        assert!(parse_public_key_hex(&keypair.public_key_hex()).is_ok());
        let bad_payload = format!("RSK1.{}.AAAA", URL_SAFE_NO_PAD.encode(b"not json"));
        assert!(matches!(
            verify_token(&bad_payload, keypair.public_key_bytes()),
            Err(LicenseError::InvalidSignature) | Err(LicenseError::InvalidPayload(_))
        ));
    }

    #[test]
    fn generated_keypair_is_deterministic_from_seed_hex() {
        let keypair = LicenseKeypair::from_seed_hex(&keypair_seed()).expect("keypair");
        let restored = LicenseKeypair::from_seed_hex(&keypair.seed_hex()).expect("restored");
        assert_eq!(restored.public_key_hex(), keypair.public_key_hex());
    }

    fn keypair_seed() -> String {
        "11".repeat(32)
    }
}

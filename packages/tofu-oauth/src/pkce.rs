//! RFC 7636 PKCE (Proof Key for Code Exchange) and secure token/ID generators.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::OAuthError;
use crate::json_util::constant_time_eq;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkceCodes {
    pub code_verifier: String,
    pub code_challenge: String,
}

/// Fill a byte buffer with OS CSPRNG bytes.
pub fn random_bytes(buf: &mut [u8]) -> Result<(), OAuthError> {
    getrandom::getrandom(buf)
        .map_err(|e| OAuthError::runtime_error(format!("CSPRNG unavailable: {e}")))
}

/// Generate a lowercase hex string from `num_bytes` CSPRNG bytes.
pub fn random_hex(num_bytes: usize) -> Result<String, OAuthError> {
    let mut buf = vec![0u8; num_bytes];
    random_bytes(&mut buf)?;
    Ok(hex::encode(buf))
}

/// Compute RFC 7636 S256 code challenge from a code verifier.
pub fn compute_pkce_challenge(code_verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let digest = hasher.finalize();
    URL_SAFE_NO_PAD.encode(digest)
}

/// Generate a PKCE code verifier (96 random bytes base64url no-pad, 128 chars)
/// and its SHA-256 S256 challenge (43 chars).
pub fn generate_pkce_codes() -> Result<PkceCodes, OAuthError> {
    let mut verifier_bytes = [0u8; 96];
    random_bytes(&mut verifier_bytes)?;
    let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let code_challenge = compute_pkce_challenge(&code_verifier);
    Ok(PkceCodes {
        code_verifier,
        code_challenge,
    })
}

/// Verify an RFC 7636 S256 challenge against a verifier in constant time.
pub fn verify_pkce_challenge(code_verifier: &str, code_challenge: &str) -> bool {
    let len = code_verifier.len();
    if !(43..=128).contains(&len) {
        return false;
    }
    let expected = compute_pkce_challenge(code_verifier);
    constant_time_eq(expected.as_bytes(), code_challenge.as_bytes())
}

/// Generate a 32-char lowercase hex CSRF state token (UUID4 hex shape).
pub fn generate_state_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Generate a canonical UUIDv4 hyphenated string.
pub fn generate_uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Generate a prefixed opaque identifier (e.g. `oa_<32hex>` or `cred_<32hex>`).
pub fn generate_prefixed_id(prefix: &str, num_bytes: usize) -> Result<String, OAuthError> {
    Ok(format!("{prefix}{}", random_hex(num_bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_generation_and_verification_match_rfc7636() {
        let pair = generate_pkce_codes().unwrap();
        assert_eq!(pair.code_verifier.len(), 128);
        assert_eq!(pair.code_challenge.len(), 43);
        assert!(!pair.code_verifier.contains('='));
        assert!(!pair.code_challenge.contains('='));
        assert!(verify_pkce_challenge(
            &pair.code_verifier,
            &pair.code_challenge
        ));
        assert!(!verify_pkce_challenge(
            &pair.code_verifier,
            "wrong_challenge"
        ));
    }

    #[test]
    fn rfc7636_appendix_b_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(compute_pkce_challenge(verifier), expected);
        assert!(verify_pkce_challenge(verifier, expected));
    }
}

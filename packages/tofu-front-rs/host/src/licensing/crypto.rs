//! Offline Ed25519 license signing and verification over `ring`.
//!
//! Token wire format:
//!   `tofu.license.v1.<base64url_no_pad(payload_json)>.<base64url_no_pad(ed25519_sig)>`
//!
//! Signing input (domain-separated):
//!   `tofu.license.v1\n<base64url_no_pad(payload_json)>`

use std::collections::HashSet;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use sha2::{Digest, Sha256};

use crate::licensing::model::{
    CommercialTier, EntitlementReport, LicenseError, LicensePayload, LicenseStatus, LicenseSubject,
    ENTITLEMENTS_SCHEMA, LICENSE_TOKEN_PREFIX,
};
use crate::licensing::policy::{community_report, evaluate_features};

pub struct SigningKeypair {
    pkcs8_bytes: Vec<u8>,
    keypair: Ed25519KeyPair,
}

impl SigningKeypair {
    pub fn generate() -> Result<Self, LicenseError> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| LicenseError::Crypto("failed to generate Ed25519 keypair".to_string()))?;
        Self::from_pkcs8_bytes(pkcs8.as_ref().to_vec())
    }

    pub fn from_pkcs8_bytes(pkcs8_bytes: Vec<u8>) -> Result<Self, LicenseError> {
        let keypair = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes).map_err(|_| {
            LicenseError::InvalidKey("invalid Ed25519 PKCS#8 private key".to_string())
        })?;
        Ok(Self {
            pkcs8_bytes,
            keypair,
        })
    }

    pub fn from_pkcs8_b64(encoded: &str) -> Result<Self, LicenseError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|e| LicenseError::InvalidKey(format!("base64url decode failed: {e}")))?;
        Self::from_pkcs8_bytes(bytes)
    }

    pub fn private_pkcs8_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.pkcs8_bytes)
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        self.keypair.public_key().as_ref()
    }

    pub fn public_key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public_key_bytes())
    }

    pub fn key_id(&self) -> String {
        key_id_for_public_bytes(self.public_key_bytes())
    }

    pub fn sign_license(&self, payload: &LicensePayload) -> Result<String, LicenseError> {
        payload.validate()?;
        let json = serde_json::to_vec(payload)
            .map_err(|e| LicenseError::InvalidPayload(format!("serialize failed: {e}")))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(&json);
        let signing_input = signing_message(&payload_b64);
        let sig = self.keypair.sign(&signing_input);
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("{LICENSE_TOKEN_PREFIX}.{payload_b64}.{sig_b64}"))
    }
}

pub fn key_id_for_public_bytes(public_bytes: &[u8]) -> String {
    let digest = Sha256::digest(public_bytes);
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn signing_message(payload_b64: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(LICENSE_TOKEN_PREFIX.len() + 1 + payload_b64.len());
    msg.extend_from_slice(LICENSE_TOKEN_PREFIX.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(payload_b64.as_bytes());
    msg
}

/// Offline verification and entitlement evaluation.
///
/// Fails closed to `CommercialTier::Community` on malformed tokens, invalid
/// signatures, revoked license IDs, or licenses past `grace_until`.
pub fn verify_and_evaluate(
    token: Option<&str>,
    trusted_public_keys_b64: &[&str],
    revoked_license_ids: &HashSet<String>,
    now_unix: u64,
    fallback_subject: LicenseSubject,
) -> EntitlementReport {
    let raw = match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => raw,
        None => return community_report(LicenseStatus::CommunityDefault, fallback_subject),
    };

    let rest = match raw.strip_prefix(&format!("{LICENSE_TOKEN_PREFIX}.")) {
        Some(r) => r,
        None => return community_report(LicenseStatus::Malformed, fallback_subject),
    };

    let (payload_b64, sig_b64) = match rest.split_once('.') {
        Some((p, s)) if !p.is_empty() && !s.is_empty() && !s.contains('.') => (p, s),
        _ => return community_report(LicenseStatus::Malformed, fallback_subject),
    };

    let sig_bytes = match URL_SAFE_NO_PAD.decode(sig_b64) {
        Ok(bytes) => bytes,
        Err(_) => return community_report(LicenseStatus::Malformed, fallback_subject),
    };

    let signing_input = signing_message(payload_b64);
    let mut matched_key_id: Option<String> = None;
    for pk_b64 in trusted_public_keys_b64 {
        let Ok(pk_bytes) = URL_SAFE_NO_PAD.decode(pk_b64.trim()) else {
            continue;
        };
        let verifier = UnparsedPublicKey::new(&signature::ED25519, &pk_bytes);
        if verifier.verify(&signing_input, &sig_bytes).is_ok() {
            matched_key_id = Some(key_id_for_public_bytes(&pk_bytes));
            break;
        }
    }

    let Some(key_id) = matched_key_id else {
        return community_report(LicenseStatus::InvalidSignature, fallback_subject);
    };

    let payload_bytes = match URL_SAFE_NO_PAD.decode(payload_b64) {
        Ok(bytes) => bytes,
        Err(_) => return community_report(LicenseStatus::Malformed, fallback_subject),
    };

    let payload: LicensePayload = match serde_json::from_slice(&payload_bytes) {
        Ok(p) => p,
        Err(_) => return community_report(LicenseStatus::Malformed, fallback_subject),
    };

    if payload.validate().is_err() || payload.issued_at > now_unix {
        return community_report(LicenseStatus::Malformed, fallback_subject);
    }

    if revoked_license_ids.contains(&payload.license_id) {
        return EntitlementReport {
            schema: ENTITLEMENTS_SCHEMA.to_string(),
            tier: CommercialTier::Community,
            status: LicenseStatus::Revoked,
            subject: payload.subject,
            license_id: Some(payload.license_id),
            key_id: Some(key_id),
            issued_at: Some(payload.issued_at),
            expires_at: payload.expires_at,
            grace_until: payload.grace_until,
            seats: 1,
            max_devices: CommercialTier::Community.default_max_devices(),
            features: evaluate_features(CommercialTier::Community, &[], &[]),
        };
    }

    let status = match payload.expires_at {
        None => LicenseStatus::Active,
        Some(exp) if now_unix <= exp => LicenseStatus::Active,
        Some(exp) => {
            let grace = payload.grace_until.unwrap_or(exp);
            if now_unix <= grace {
                LicenseStatus::GracePeriod
            } else {
                LicenseStatus::Expired
            }
        }
    };

    if status == LicenseStatus::Expired {
        return EntitlementReport {
            schema: ENTITLEMENTS_SCHEMA.to_string(),
            tier: CommercialTier::Community,
            status,
            subject: payload.subject,
            license_id: Some(payload.license_id),
            key_id: Some(key_id),
            issued_at: Some(payload.issued_at),
            expires_at: payload.expires_at,
            grace_until: payload.grace_until,
            seats: 1,
            max_devices: CommercialTier::Community.default_max_devices(),
            features: evaluate_features(CommercialTier::Community, &[], &[]),
        };
    }

    let max_devices = payload
        .max_devices
        .or_else(|| payload.tier.default_max_devices());
    let features = evaluate_features(
        payload.tier,
        &payload.extra_features,
        &payload.denied_features,
    );

    EntitlementReport {
        schema: ENTITLEMENTS_SCHEMA.to_string(),
        tier: payload.tier,
        status,
        subject: payload.subject,
        license_id: Some(payload.license_id),
        key_id: Some(key_id),
        issued_at: Some(payload.issued_at),
        expires_at: payload.expires_at,
        grace_until: payload.grace_until,
        seats: payload.seats,
        max_devices,
        features,
    }
}

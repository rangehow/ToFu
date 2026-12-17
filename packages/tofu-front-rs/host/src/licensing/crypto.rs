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

/// Normalize an optional tenant identifier by trimming whitespace and treating
/// blank values as `None` (personal/single-user scope).
pub(crate) fn normalize_tenant(tenant: Option<&str>) -> Option<&str> {
    tenant.map(str::trim).filter(|s| !s.is_empty())
}

/// Offline verification and entitlement evaluation.
///
/// Fails closed to `CommercialTier::Community` on malformed tokens, invalid
/// signatures, revoked license IDs, licenses past `grace_until`, or tenant
/// mismatches when `fallback_subject.tenant_id` is non-blank.
///
/// When `fallback_subject.tenant_id` is absent or blank, this performs
/// tenant-unscoped offline inspection for legacy callers; callers enforcing a
/// tenant boundary (including personal `None` callers that must reject
/// tenant-bound tokens) should call [`verify_and_evaluate_for_tenant`].
pub fn verify_and_evaluate(
    token: Option<&str>,
    trusted_public_keys_b64: &[&str],
    revoked_license_ids: &HashSet<String>,
    now_unix: u64,
    fallback_subject: LicenseSubject,
) -> EntitlementReport {
    let expected_tenant =
        normalize_tenant(fallback_subject.tenant_id.as_deref()).map(str::to_owned);
    verify_and_evaluate_inner(
        token,
        trusted_public_keys_b64,
        revoked_license_ids,
        now_unix,
        expected_tenant.as_deref().map(Some),
        fallback_subject,
    )
}

/// Offline verification and entitlement evaluation bound to `expected_tenant`.
///
/// Both `expected_tenant` and `payload.subject.tenant_id` are normalized via
/// [`normalize_tenant`]. Any mismatch (including a tenant-bound token presented
/// for a personal `None`/blank caller or a personal token presented for a
/// tenant-scoped caller) fails closed to `CommercialTier::Community` with
/// `LicenseStatus::Malformed` and `fallback_subject`, before returning any
/// token subject, revocation, or expiry metadata.
pub fn verify_and_evaluate_for_tenant(
    token: Option<&str>,
    trusted_public_keys_b64: &[&str],
    revoked_license_ids: &HashSet<String>,
    now_unix: u64,
    expected_tenant: Option<&str>,
    mut fallback_subject: LicenseSubject,
) -> EntitlementReport {
    let expected = normalize_tenant(expected_tenant);
    fallback_subject.tenant_id = expected.map(str::to_owned);
    verify_and_evaluate_inner(
        token,
        trusted_public_keys_b64,
        revoked_license_ids,
        now_unix,
        Some(expected),
        fallback_subject,
    )
}

fn verify_and_evaluate_inner(
    token: Option<&str>,
    trusted_public_keys_b64: &[&str],
    revoked_license_ids: &HashSet<String>,
    now_unix: u64,
    expected_tenant: Option<Option<&str>>,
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

    if let Some(expected) = expected_tenant {
        if normalize_tenant(payload.subject.tenant_id.as_deref()) != expected {
            return community_report(LicenseStatus::Malformed, fallback_subject);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::licensing::model::LICENSE_PAYLOAD_SCHEMA;

    fn sign_for_tenant(kp: &SigningKeypair, tenant_id: Option<&str>) -> String {
        kp.sign_license(&LicensePayload {
            schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
            license_id: format!("lic_{}", tenant_id.unwrap_or("personal")),
            issuer: "tofu.studio".to_owned(),
            subject: LicenseSubject {
                owner_user_id: "user_1".to_owned(),
                tenant_id: tenant_id.map(str::to_owned),
                display_name: Some("Secret Org".to_owned()),
                billing_email: Some("billing@secret.example".to_owned()),
            },
            tier: CommercialTier::Pro,
            seats: 5,
            max_devices: Some(5),
            issued_at: 1_700_000_000,
            expires_at: Some(1_800_000_000),
            grace_until: None,
            extra_features: vec![],
            denied_features: vec![],
            order_ref: Some("ord_1".to_owned()),
        })
        .expect("sign")
    }

    fn subject_for(tenant_id: Option<&str>) -> LicenseSubject {
        LicenseSubject {
            owner_user_id: "caller_1".to_owned(),
            tenant_id: tenant_id.map(str::to_owned),
            display_name: None,
            billing_email: None,
        }
    }

    #[test]
    fn verify_and_evaluate_rejects_cross_tenant_and_personal_tokens_for_tenant_caller() {
        let kp = SigningKeypair::generate().expect("keygen");
        let pk = kp.public_key_b64();
        let other_tok = sign_for_tenant(&kp, Some("other"));
        let personal_tok = sign_for_tenant(&kp, None);
        let acme_tok = sign_for_tenant(&kp, Some("acme"));

        let cross = verify_and_evaluate(
            Some(&other_tok),
            &[pk.as_str()],
            &HashSet::new(),
            1_710_000_000,
            subject_for(Some("acme")),
        );
        assert_eq!(cross.tier, CommercialTier::Community);
        assert_eq!(cross.status, LicenseStatus::Malformed);
        assert_eq!(cross.subject.tenant_id.as_deref(), Some("acme"));
        assert!(cross.license_id.is_none());

        let personal_on_tenant = verify_and_evaluate(
            Some(&personal_tok),
            &[pk.as_str()],
            &HashSet::new(),
            1_710_000_000,
            subject_for(Some("acme")),
        );
        assert_eq!(personal_on_tenant.tier, CommercialTier::Community);
        assert_eq!(personal_on_tenant.status, LicenseStatus::Malformed);

        let matched = verify_and_evaluate(
            Some(&acme_tok),
            &[pk.as_str()],
            &HashSet::new(),
            1_710_000_000,
            subject_for(Some("acme")),
        );
        assert_eq!(matched.tier, CommercialTier::Pro);
        assert_eq!(matched.status, LicenseStatus::Active);
    }

    #[test]
    fn verify_and_evaluate_for_tenant_enforces_bidirectional_binding_without_leaking_metadata() {
        let kp = SigningKeypair::generate().expect("keygen");
        let pk = kp.public_key_b64();
        let acme_tok = sign_for_tenant(&kp, Some("acme"));
        let blank_tok = sign_for_tenant(&kp, Some("   "));
        let personal_tok = sign_for_tenant(&kp, None);
        let mut revoked = HashSet::new();
        revoked.insert("lic_acme".to_owned());

        // Tenant-bound token rejected for personal callers (None / blank), even when revoked
        // or expired, without leaking license_id, subject, or revocation/expiry status.
        for personal in [None, Some(""), Some("  ")] {
            let report = verify_and_evaluate_for_tenant(
                Some(&acme_tok),
                &[pk.as_str()],
                &revoked,
                1_900_000_000,
                personal,
                subject_for(personal),
            );
            assert_eq!(report.tier, CommercialTier::Community);
            assert_eq!(report.status, LicenseStatus::Malformed);
            assert_eq!(report.subject.owner_user_id, "caller_1");
            assert_eq!(report.subject.tenant_id, None);
            assert!(report.license_id.is_none());
            assert!(report.key_id.is_none());
        }

        // Cross-tenant revoked token also fails closed as Malformed with no metadata leak.
        let cross = verify_and_evaluate_for_tenant(
            Some(&acme_tok),
            &[pk.as_str()],
            &revoked,
            1_710_000_000,
            Some("other"),
            subject_for(Some("other")),
        );
        assert_eq!(cross.tier, CommercialTier::Community);
        assert_eq!(cross.status, LicenseStatus::Malformed);
        assert_eq!(cross.subject.tenant_id.as_deref(), Some("other"));
        assert!(cross.license_id.is_none());

        // Same-tenant revoked token still reports Revoked.
        let same_revoked = verify_and_evaluate_for_tenant(
            Some(&acme_tok),
            &[pk.as_str()],
            &revoked,
            1_710_000_000,
            Some(" acme "),
            subject_for(Some(" acme ")),
        );
        assert_eq!(same_revoked.status, LicenseStatus::Revoked);

        // Personal/blank token rejected on tenant caller, accepted on personal/blank caller.
        for tok in [&personal_tok, &blank_tok] {
            let denied = verify_and_evaluate_for_tenant(
                Some(tok),
                &[pk.as_str()],
                &HashSet::new(),
                1_710_000_000,
                Some("acme"),
                subject_for(Some("acme")),
            );
            assert_eq!(denied.tier, CommercialTier::Community);
            assert_eq!(denied.status, LicenseStatus::Malformed);

            for personal in [None, Some("")] {
                let ok = verify_and_evaluate_for_tenant(
                    Some(tok),
                    &[pk.as_str()],
                    &HashSet::new(),
                    1_710_000_000,
                    personal,
                    subject_for(personal),
                );
                assert_eq!(ok.tier, CommercialTier::Pro);
                assert_eq!(ok.status, LicenseStatus::Active);
            }
        }
    }
}

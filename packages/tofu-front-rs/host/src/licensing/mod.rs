//! `tofu-licensing` — Offline-verifiable Ed25519 commercial licensing and
//! tier entitlement authority for ToFu Studio.
//!
//! Contract authority: `contracts/commercial_entitlements_v1.schema.json`
//! Architecture doc:   `docs/COMMERCIALIZATION.md`

pub mod admin;
pub mod cli;
pub mod crypto;
pub mod devices;
mod distribution;
pub mod ledger;
pub mod model;
pub mod policy;
pub mod store;
pub(crate) mod workflows;

pub fn is_commercial_distribution_build() -> bool {
    distribution::is_embedded_commercial()
}

pub fn distribution_verification() -> String {
    distribution::verification(&distribution::public_keys())
}

pub use admin::{
    AdminError, AdminMintRequest, AdminMintResult, AdminOverview, AdminStats, IssuedLicenseRecord,
    IssuerPublicSummary,
};
pub use crypto::{key_id_for_public_bytes, verify_and_evaluate, SigningKeypair};
pub use devices::{DeviceError, DeviceSeat, DeviceSeatSummary};
pub use ledger::{
    DeliverableKind, DeliverableLedgerSummary, DeliverableReceipt, ExportGateEvaluation,
    ExportMode, StudioCertificate, STUDIO_CERTIFICATE_SCHEMA,
};
pub use model::{
    AccessDecision, CommercialFeature, CommercialTier, EntitlementReport, LicenseError,
    LicensePayload, LicenseStatus, LicenseSubject, ENTITLEMENTS_SCHEMA, LICENSE_PAYLOAD_SCHEMA,
    LICENSE_TOKEN_PREFIX,
};
pub use policy::{
    community_report, evaluate_feature_for_tier, evaluate_features, self_hosted_report,
};
pub use store::{LicenseStore, OwnerLicenseSnapshot, StoreError};

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn sample_payload(
        tier: CommercialTier,
        issued_at: u64,
        expires_at: Option<u64>,
        grace_until: Option<u64>,
    ) -> LicensePayload {
        LicensePayload {
            schema: LICENSE_PAYLOAD_SCHEMA.to_string(),
            license_id: "lic_test_001".to_string(),
            issuer: "tofu.studio".to_string(),
            subject: LicenseSubject {
                owner_user_id: "user_42".to_string(),
                tenant_id: Some("lab_ai_nlp".to_string()),
                display_name: Some("Range Lab".to_string()),
                billing_email: Some("pi@example.edu".to_string()),
            },
            tier,
            seats: if tier == CommercialTier::Lab { 25 } else { 1 },
            max_devices: None,
            issued_at,
            expires_at,
            grace_until,
            extra_features: vec![],
            denied_features: vec![],
            order_ref: Some("ord_paddle_9981".to_string()),
        }
    }

    #[test]
    fn community_default_returns_preview_and_upgrade_verdicts() {
        let report = verify_and_evaluate(
            None,
            &[],
            &HashSet::new(),
            1_800_000_000,
            LicenseSubject::personal("local_1"),
        );
        assert_eq!(report.schema, ENTITLEMENTS_SCHEMA);
        assert_eq!(report.tier, CommercialTier::Community);
        assert_eq!(report.status, LicenseStatus::CommunityDefault);
        assert_eq!(report.seats, 1);
        assert_eq!(report.max_devices, Some(1));
        assert!(matches!(
            report.features[&CommercialFeature::PaperStudioCleanExport],
            AccessDecision::PreviewOnly {
                upgrade_tier: CommercialTier::Pro,
                ..
            }
        ));
        assert!(matches!(
            report.features[&CommercialFeature::CloudChannelRelay],
            AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Pro,
                ..
            }
        ));
        assert!(matches!(
            report.features[&CommercialFeature::TeamPrivateOverlay],
            AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Lab,
                ..
            }
        ));
    }

    #[test]
    fn roundtrip_sign_and_verify_pro_license_offline() {
        let kp = SigningKeypair::generate().expect("keygen");
        let payload = sample_payload(
            CommercialTier::Pro,
            1_700_000_000,
            Some(1_731_536_000),
            Some(1_732_140_800),
        );
        let token = kp.sign_license(&payload).expect("sign");
        assert!(token.starts_with("tofu.license.v1."));

        let pk = kp.public_key_b64();
        let report = verify_and_evaluate(
            Some(&token),
            &[pk.as_str()],
            &HashSet::new(),
            1_710_000_000,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(report.tier, CommercialTier::Pro);
        assert_eq!(report.status, LicenseStatus::Active);
        assert_eq!(report.subject.owner_user_id, "user_42");
        assert_eq!(report.max_devices, Some(5));
        assert_eq!(report.key_id.as_deref(), Some(kp.key_id().as_str()));
        assert!(report.features[&CommercialFeature::PaperStudioCleanExport].is_allowed());
        assert!(report.features[&CommercialFeature::CloudChannelRelay].is_allowed());
        assert!(report.features[&CommercialFeature::MultiSubscriptionOverflow].is_allowed());
        assert!(!report.features[&CommercialFeature::TeamPrivateOverlay].is_allowed());
    }

    #[test]
    fn grace_period_keeps_work_uninterrupted_then_fails_closed_on_expiry() {
        let kp = SigningKeypair::generate().expect("keygen");
        let issued = 1_700_000_000;
        let expires = issued + 86_400 * 30;
        let grace_until = expires + 86_400 * 7;
        let token = kp
            .sign_license(&sample_payload(
                CommercialTier::Lab,
                issued,
                Some(expires),
                Some(grace_until),
            ))
            .expect("sign");
        let pk = kp.public_key_b64();

        // Inside grace window: stays Lab with GracePeriod warning status
        let in_grace = verify_and_evaluate(
            Some(&token),
            &[pk.as_str()],
            &HashSet::new(),
            expires + 3_600,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(in_grace.tier, CommercialTier::Lab);
        assert_eq!(in_grace.status, LicenseStatus::GracePeriod);
        assert_eq!(in_grace.seats, 25);
        assert_eq!(in_grace.max_devices, None);
        assert!(in_grace.features[&CommercialFeature::TeamPrivateOverlay].is_allowed());

        // Past grace window: fails closed to Community
        let expired = verify_and_evaluate(
            Some(&token),
            &[pk.as_str()],
            &HashSet::new(),
            grace_until + 1,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(expired.tier, CommercialTier::Community);
        assert_eq!(expired.status, LicenseStatus::Expired);
        assert_eq!(expired.seats, 1);
        assert!(!expired.features[&CommercialFeature::PaperStudioCleanExport].is_allowed());
    }

    #[test]
    fn tampered_payload_or_wrong_key_fails_closed() {
        let kp = SigningKeypair::generate().expect("keygen");
        let other_kp = SigningKeypair::generate().expect("other keygen");
        let token = kp
            .sign_license(&sample_payload(
                CommercialTier::Pro,
                1_700_000_000,
                None,
                None,
            ))
            .expect("sign");

        // Wrong public key
        let wrong_pk = other_kp.public_key_b64();
        let wrong = verify_and_evaluate(
            Some(&token),
            &[wrong_pk.as_str()],
            &HashSet::new(),
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(wrong.tier, CommercialTier::Community);
        assert_eq!(wrong.status, LicenseStatus::InvalidSignature);

        // Tamper one byte in the payload segment
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let last_ch = parts[3].pop().unwrap();
        parts[3].push(if last_ch == 'A' { 'B' } else { 'A' });
        let tampered = parts.join(".");

        let pk = kp.public_key_b64();
        let res = verify_and_evaluate(
            Some(&tampered),
            &[pk.as_str()],
            &HashSet::new(),
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(res.tier, CommercialTier::Community);
        assert_eq!(res.status, LicenseStatus::InvalidSignature);
    }

    #[test]
    fn key_rotation_and_revocation_work_deterministically() {
        let old_kp = SigningKeypair::generate().expect("old");
        let new_kp = SigningKeypair::generate().expect("new");
        let token = old_kp
            .sign_license(&sample_payload(
                CommercialTier::Pro,
                1_700_000_000,
                None,
                None,
            ))
            .expect("sign");
        let old_pk = old_kp.public_key_b64();
        let new_pk = new_kp.public_key_b64();

        // Both keys trusted during rotation
        let rotated = verify_and_evaluate(
            Some(&token),
            &[new_pk.as_str(), old_pk.as_str()],
            &HashSet::new(),
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(rotated.status, LicenseStatus::Active);
        assert_eq!(rotated.tier, CommercialTier::Pro);

        // Revoked license ID fails closed
        let mut revoked = HashSet::new();
        revoked.insert("lic_test_001".to_string());
        let rev_res = verify_and_evaluate(
            Some(&token),
            &[new_pk.as_str(), old_pk.as_str()],
            &revoked,
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        assert_eq!(rev_res.status, LicenseStatus::Revoked);
        assert_eq!(rev_res.tier, CommercialTier::Community);
    }

    #[test]
    fn denied_features_override_tier_and_extra_features() {
        let kp = SigningKeypair::generate().expect("keygen");
        let mut payload = sample_payload(CommercialTier::Pro, 1_700_000_000, None, None);
        payload.extra_features = vec![CommercialFeature::PrioritySupport];
        payload.denied_features = vec![CommercialFeature::CloudChannelRelay];
        let token = kp.sign_license(&payload).expect("sign");
        let pk = kp.public_key_b64();

        let report = verify_and_evaluate(
            Some(&token),
            &[pk.as_str()],
            &HashSet::new(),
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        assert!(report.features[&CommercialFeature::PrioritySupport].is_allowed());
        assert!(!report.features[&CommercialFeature::CloudChannelRelay].is_allowed());
    }

    #[test]
    fn invalid_payload_rejected_before_signing() {
        let kp = SigningKeypair::generate().expect("keygen");
        let mut bad = sample_payload(
            CommercialTier::Pro,
            1_700_000_000,
            Some(1_700_010_000),
            Some(1_700_005_000),
        );
        assert!(kp.sign_license(&bad).is_err());
        bad.grace_until = Some(1_700_020_000);
        bad.seats = 0;
        assert!(kp.sign_license(&bad).is_err());
    }

    #[test]
    fn entitlement_report_matches_contract_schema_keys() {
        let kp = SigningKeypair::generate().expect("keygen");
        let token = kp
            .sign_license(&sample_payload(
                CommercialTier::Pro,
                1_700_000_000,
                None,
                None,
            ))
            .expect("sign");
        let pk = kp.public_key_b64();
        let report = verify_and_evaluate(
            Some(&token),
            &[pk.as_str()],
            &HashSet::new(),
            1_700_000_100,
            LicenseSubject::personal("fallback"),
        );
        let value = serde_json::to_value(&report).expect("serialize");
        let obj = value.as_object().expect("json object");
        for required in ["schema", "tier", "status", "subject", "features"] {
            assert!(
                obj.contains_key(required),
                "missing required key {required}"
            );
        }
        assert_eq!(
            obj["features"].as_object().unwrap().len(),
            CommercialFeature::ALL.len()
        );
    }
}

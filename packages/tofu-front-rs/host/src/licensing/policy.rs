//! Deterministic commercial tier and feature entitlement matrix.
//!
//! Policy is purely license-driven: no hardware probe, CPU count, or memory
//! headroom ever enters commercial feature evaluation.

use std::collections::{BTreeMap, BTreeSet};

use crate::licensing::model::{
    AccessDecision, CommercialFeature, CommercialTier, EntitlementReport, LicenseStatus,
    LicenseSubject, ENTITLEMENTS_SCHEMA,
};

pub fn evaluate_feature_for_tier(
    tier: CommercialTier,
    feature: CommercialFeature,
) -> AccessDecision {
    match tier {
        CommercialTier::Community => match feature {
            CommercialFeature::OfficeWorldFull => AccessDecision::PreviewOnly {
                preview_limit: "Standard single-room studio view".to_string(),
                upgrade_tier: CommercialTier::Pro,
                reason: "Upgrade to ToFu Studio Pro for custom office themes and full team workspace".to_string(),
            },
            CommercialFeature::PaperStudioCleanExport => AccessDecision::PreviewOnly {
                preview_limit: "Full audit summary + first 3 pages preview".to_string(),
                upgrade_tier: CommercialTier::Pro,
                reason: "Upgrade to ToFu Studio Pro to export clean, verified LaTeX/PDF packages".to_string(),
            },
            CommercialFeature::PdfRelayoutFullExport => AccessDecision::PreviewOnly {
                preview_limit: "First 3 pages layout-preserved translation preview".to_string(),
                upgrade_tier: CommercialTier::Pro,
                reason: "Upgrade to ToFu Studio Pro for full-document bilingual PDF export".to_string(),
            },
            CommercialFeature::SlidesMorphCleanExport => AccessDecision::PreviewOnly {
                preview_limit: "Watermarked PPTX preview export".to_string(),
                upgrade_tier: CommercialTier::Pro,
                reason: "Upgrade to ToFu Studio Pro for clean, watermark-free Morph PPTX export".to_string(),
            },
            CommercialFeature::MotionVideoHdExport => AccessDecision::PreviewOnly {
                preview_limit: "720p watermarked preview video".to_string(),
                upgrade_tier: CommercialTier::Pro,
                reason: "Upgrade to ToFu Studio Pro for clean 1080p/4K explainer video export".to_string(),
            },
            CommercialFeature::CloudChannelRelay => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Pro,
                reason: "Zero-config WeChat/Feishu/Telegram cloud relay requires ToFu Studio Pro".to_string(),
            },
            CommercialFeature::MultiSubscriptionOverflow => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Pro,
                reason: "Automatic multi-subscription credit overflow requires ToFu Studio Pro".to_string(),
            },
            CommercialFeature::ResourceFabricCluster => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Pro,
                reason: "Multi-device Resource Fabric clustering requires ToFu Studio Pro".to_string(),
            },
            CommercialFeature::TeamPrivateOverlay => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Lab,
                reason: "Multi-user intranet deployment and private overlays require ToFu Research Lab or Enterprise".to_string(),
            },
            CommercialFeature::PrioritySupport => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Lab,
                reason: "Priority institutional support requires ToFu Research Lab or Enterprise".to_string(),
            },
        },
        CommercialTier::Pro => match feature {
            CommercialFeature::TeamPrivateOverlay => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Lab,
                reason: "Multi-user intranet deployment and private overlays require ToFu Research Lab or Enterprise".to_string(),
            },
            CommercialFeature::PrioritySupport => AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Lab,
                reason: "Priority institutional support requires ToFu Research Lab or Enterprise".to_string(),
            },
            _ => AccessDecision::Allowed,
        },
        CommercialTier::SelfHosted | CommercialTier::Lab | CommercialTier::Enterprise => {
            AccessDecision::Allowed
        }
    }
}

pub fn evaluate_features(
    tier: CommercialTier,
    extra_features: &[CommercialFeature],
    denied_features: &[CommercialFeature],
) -> BTreeMap<CommercialFeature, AccessDecision> {
    let extra: BTreeSet<CommercialFeature> = extra_features.iter().copied().collect();
    let denied: BTreeSet<CommercialFeature> = denied_features.iter().copied().collect();

    let mut map = BTreeMap::new();
    for feature in CommercialFeature::ALL {
        let decision = if denied.contains(&feature) {
            AccessDecision::RequiresUpgrade {
                required_tier: CommercialTier::Enterprise,
                reason: "Feature explicitly restricted by license policy".to_string(),
            }
        } else if extra.contains(&feature) {
            AccessDecision::Allowed
        } else {
            evaluate_feature_for_tier(tier, feature)
        };
        map.insert(feature, decision);
    }
    map
}

pub fn self_hosted_report(subject: LicenseSubject) -> EntitlementReport {
    EntitlementReport {
        schema: ENTITLEMENTS_SCHEMA.to_string(),
        tier: CommercialTier::SelfHosted,
        status: LicenseStatus::SelfHosted,
        subject,
        license_id: None,
        key_id: None,
        issued_at: None,
        expires_at: None,
        grace_until: None,
        seats: 1,
        max_devices: CommercialTier::SelfHosted.default_max_devices(),
        features: evaluate_features(CommercialTier::SelfHosted, &[], &[]),
    }
}

pub fn community_report(status: LicenseStatus, subject: LicenseSubject) -> EntitlementReport {
    EntitlementReport {
        schema: ENTITLEMENTS_SCHEMA.to_string(),
        tier: CommercialTier::Community,
        status,
        subject,
        license_id: None,
        key_id: None,
        issued_at: None,
        expires_at: None,
        grace_until: None,
        seats: 1,
        max_devices: CommercialTier::Community.default_max_devices(),
        features: evaluate_features(CommercialTier::Community, &[], &[]),
    }
}

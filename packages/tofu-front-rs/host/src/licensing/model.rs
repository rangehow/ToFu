//! Canonical domain types for ToFu commercial tiers, signed offline license
//! payloads, and entitlement verdicts (`contracts/commercial_entitlements_v1.schema.json`).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const ENTITLEMENTS_SCHEMA: &str = "tofu.commercial-entitlements/v1";
pub const LICENSE_PAYLOAD_SCHEMA: &str = "tofu.license-payload/v1";
pub const LICENSE_TOKEN_PREFIX: &str = "tofu.license.v1";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LicenseError {
    #[error("invalid commercial tier: {0}")]
    InvalidTier(String),
    #[error("invalid commercial feature: {0}")]
    InvalidFeature(String),
    #[error("invalid license payload: {0}")]
    InvalidPayload(String),
    #[error("invalid key material: {0}")]
    InvalidKey(String),
    #[error("crypto operation failed: {0}")]
    Crypto(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommercialTier {
    SelfHosted,
    Community,
    Pro,
    Lab,
    Enterprise,
}

impl CommercialTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfHosted => "self_hosted",
            Self::Community => "community",
            Self::Pro => "pro",
            Self::Lab => "lab",
            Self::Enterprise => "enterprise",
        }
    }

    /// Default device allowance for the tier when the license does not specify one.
    /// `None` denotes no commercial device cap (explicit license policy, never a hardware probe).
    pub const fn default_max_devices(self) -> Option<u32> {
        match self {
            Self::Community => Some(1),
            Self::Pro => Some(5),
            Self::SelfHosted | Self::Lab | Self::Enterprise => None,
        }
    }
}

impl fmt::Display for CommercialTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommercialTier {
    type Err = LicenseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "self_hosted" | "self-hosted" | "selfhosted" => Ok(Self::SelfHosted),
            "community" | "free" => Ok(Self::Community),
            "pro" | "studio" => Ok(Self::Pro),
            "lab" | "team" => Ok(Self::Lab),
            "enterprise" => Ok(Self::Enterprise),
            other => Err(LicenseError::InvalidTier(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommercialFeature {
    OfficeWorldFull,
    PaperStudioCleanExport,
    PdfRelayoutFullExport,
    SlidesMorphCleanExport,
    MotionVideoHdExport,
    CloudChannelRelay,
    MultiSubscriptionOverflow,
    ResourceFabricCluster,
    TeamPrivateOverlay,
    PrioritySupport,
}

impl CommercialFeature {
    pub const ALL: [CommercialFeature; 10] = [
        Self::OfficeWorldFull,
        Self::PaperStudioCleanExport,
        Self::PdfRelayoutFullExport,
        Self::SlidesMorphCleanExport,
        Self::MotionVideoHdExport,
        Self::CloudChannelRelay,
        Self::MultiSubscriptionOverflow,
        Self::ResourceFabricCluster,
        Self::TeamPrivateOverlay,
        Self::PrioritySupport,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OfficeWorldFull => "office_world_full",
            Self::PaperStudioCleanExport => "paper_studio_clean_export",
            Self::PdfRelayoutFullExport => "pdf_relayout_full_export",
            Self::SlidesMorphCleanExport => "slides_morph_clean_export",
            Self::MotionVideoHdExport => "motion_video_hd_export",
            Self::CloudChannelRelay => "cloud_channel_relay",
            Self::MultiSubscriptionOverflow => "multi_subscription_overflow",
            Self::ResourceFabricCluster => "resource_fabric_cluster",
            Self::TeamPrivateOverlay => "team_private_overlay",
            Self::PrioritySupport => "priority_support",
        }
    }
}

impl FromStr for CommercialFeature {
    type Err = LicenseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "office_world_full" => Ok(Self::OfficeWorldFull),
            "paper_studio_clean_export" => Ok(Self::PaperStudioCleanExport),
            "pdf_relayout_full_export" => Ok(Self::PdfRelayoutFullExport),
            "slides_morph_clean_export" => Ok(Self::SlidesMorphCleanExport),
            "motion_video_hd_export" => Ok(Self::MotionVideoHdExport),
            "cloud_channel_relay" => Ok(Self::CloudChannelRelay),
            "multi_subscription_overflow" => Ok(Self::MultiSubscriptionOverflow),
            "resource_fabric_cluster" => Ok(Self::ResourceFabricCluster),
            "team_private_overlay" => Ok(Self::TeamPrivateOverlay),
            "priority_support" => Ok(Self::PrioritySupport),
            other => Err(LicenseError::InvalidFeature(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseStatus {
    SelfHosted,
    CommunityDefault,
    Active,
    GracePeriod,
    Expired,
    InvalidSignature,
    Malformed,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseSubject {
    pub owner_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_email: Option<String>,
}

impl LicenseSubject {
    pub fn personal(owner_user_id: impl Into<String>) -> Self {
        Self {
            owner_user_id: owner_user_id.into(),
            tenant_id: None,
            display_name: None,
            billing_email: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicensePayload {
    pub schema: String,
    pub license_id: String,
    pub issuer: String,
    pub subject: LicenseSubject,
    pub tier: CommercialTier,
    pub seats: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_devices: Option<u32>,
    pub issued_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_until: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_features: Vec<CommercialFeature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_features: Vec<CommercialFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_ref: Option<String>,
}

impl LicensePayload {
    pub fn validate(&self) -> Result<(), LicenseError> {
        if self.schema != LICENSE_PAYLOAD_SCHEMA {
            return Err(LicenseError::InvalidPayload(format!(
                "expected schema {LICENSE_PAYLOAD_SCHEMA}, got {}",
                self.schema
            )));
        }
        if self.license_id.trim().is_empty() || self.license_id.len() > 128 {
            return Err(LicenseError::InvalidPayload(
                "license_id must be 1..=128 non-blank characters".to_string(),
            ));
        }
        if self.issuer.trim().is_empty() || self.issuer.len() > 128 {
            return Err(LicenseError::InvalidPayload(
                "issuer must be 1..=128 non-blank characters".to_string(),
            ));
        }
        if self.subject.owner_user_id.trim().is_empty() || self.subject.owner_user_id.len() > 128 {
            return Err(LicenseError::InvalidPayload(
                "subject.owner_user_id must be 1..=128 non-blank characters".to_string(),
            ));
        }
        if self.seats == 0 {
            return Err(LicenseError::InvalidPayload(
                "seats must be >= 1".to_string(),
            ));
        }
        if matches!(self.max_devices, Some(0)) {
            return Err(LicenseError::InvalidPayload(
                "max_devices must be >= 1 when specified".to_string(),
            ));
        }
        if let (Some(exp), Some(grace)) = (self.expires_at, self.grace_until) {
            if grace < exp {
                return Err(LicenseError::InvalidPayload(
                    "grace_until cannot be earlier than expires_at".to_string(),
                ));
            }
        }
        if let Some(exp) = self.expires_at {
            if exp < self.issued_at {
                return Err(LicenseError::InvalidPayload(
                    "expires_at cannot be earlier than issued_at".to_string(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum AccessDecision {
    Allowed,
    PreviewOnly {
        preview_limit: String,
        upgrade_tier: CommercialTier,
        reason: String,
    },
    RequiresUpgrade {
        required_tier: CommercialTier,
        reason: String,
    },
}

impl AccessDecision {
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntitlementReport {
    pub schema: String,
    pub tier: CommercialTier,
    pub status: LicenseStatus,
    pub subject: LicenseSubject,
    pub license_id: Option<String>,
    pub key_id: Option<String>,
    pub issued_at: Option<u64>,
    pub expires_at: Option<u64>,
    pub grace_until: Option<u64>,
    pub seats: u32,
    pub max_devices: Option<u32>,
    pub features: BTreeMap<CommercialFeature, AccessDecision>,
}

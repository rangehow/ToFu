//! Unified Resource Hub domain model, validation, and projection helpers.
//!
//! Pure domain layer (zero I/O): normalizes all ToFu resource classes —
//! execution nodes, local & cloud compute (including Google Colab / Gemini
//! managed runtimes), network routes/proxies/services, cloud drives &
//! workspaces, and subscriptions/providers/connectors — into one coherent,
//! searchable inventory with strict secret-redaction guarantees.

use crate::supply::{
    ResourceCharter, ResourceOpportunity, SupplyHealthRecord, SupplyTier, SupplyWaterfallTier,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const HUB_CONTRACT: &str = "tofu.resource-hub/v1";
pub const HUB_ITEMS_NAMESPACE: &str = "resource_hub.items.v1";
pub const HUB_SECRET_PURPOSE: &str = "resource_hub.item_secret";

pub const MAX_CUSTOM_ITEMS_PER_OWNER: usize = 256;
pub const MAX_NAME_LEN: usize = 128;
pub const MAX_SUBTYPE_LEN: usize = 64;
pub const MAX_PROVIDER_LEN: usize = 128;
pub const MAX_ENDPOINT_LEN: usize = 2048;
pub const MAX_MOUNT_PATH_LEN: usize = 1024;
pub const MAX_NOTES_LEN: usize = 1024;
pub const MAX_SUBSCRIPTION_LEN: usize = 128;
pub const MAX_REGION_LEN: usize = 64;
pub const MAX_TAGS: usize = 16;
pub const MAX_TAG_LEN: usize = 48;

const ALLOWED_ENDPOINT_SCHEMES: &[&str] = &[
    "http", "https", "s3", "oss", "r2", "gs", "webdav", "webdavs", "dav", "davs", "gdrive",
    "onedrive", "dropbox", "rclone", "nfs", "smb", "ssh", "tcp", "tofu",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubCategory {
    Nodes,
    Compute,
    Network,
    Storage,
    Subscriptions,
}

impl HubCategory {
    pub const ALL: [Self; 5] = [
        Self::Nodes,
        Self::Compute,
        Self::Network,
        Self::Storage,
        Self::Subscriptions,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Compute => "compute",
            Self::Network => "network",
            Self::Storage => "storage",
            Self::Subscriptions => "subscriptions",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nodes" | "node" | "devices" | "device" => Some(Self::Nodes),
            "compute" | "gpu" | "colab" => Some(Self::Compute),
            "network" | "net" | "proxy" => Some(Self::Network),
            "storage" | "drive" | "drives" | "cloud_drive" | "cloud_storage" | "workspace" => {
                Some(Self::Storage)
            }
            "subscriptions" | "subscription" | "models" | "connectors" | "mcp" => {
                Some(Self::Subscriptions)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubHealthStatus {
    Online,
    Ready,
    Degraded,
    Offline,
    Attention,
    Unconfigured,
}

impl HubHealthStatus {
    pub fn is_available(self) -> bool {
        matches!(self, Self::Online | Self::Ready)
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Attention | Self::Degraded)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubSourceKind {
    Fabric,
    Colab,
    GoogleDrive,
    RemoteAccess,
    CloudRegistry,
    LocalServe,
    NetworkConfig,
    OAuth,
    Providers,
    Mcp,
    Database,
    Browser,
    Channels,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubAccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubMetric {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
}

impl HubMetric {
    pub fn text(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone: None,
            ratio: None,
        }
    }

    pub fn with_tone(mut self, tone: impl Into<String>) -> Self {
        self.tone = Some(tone.into());
        self
    }

    pub fn with_ratio(mut self, ratio: f64) -> Self {
        if ratio.is_finite() {
            self.ratio = Some(ratio.clamp(0.0, 1.0));
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubProbeSnapshot {
    pub status: HubHealthStatus,
    pub probed_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubActionHint {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubResourceItem {
    pub id: String,
    pub category: HubCategory,
    pub subtype: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub status: HubHealthStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_mode: Option<HubAccessMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_subscription: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<HubMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub source: HubSourceKind,
    #[serde(default)]
    pub managed: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub has_secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe: Option<HubProbeSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<HubActionHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supply_tier: Option<SupplyTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_quota: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubCategoryCount {
    pub total: usize,
    pub online: usize,
    pub attention: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubHighlights {
    pub gpu_count: usize,
    pub colab_configured: bool,
    pub colab_connected: bool,
    #[serde(default)]
    pub gdrive_configured: bool,
    #[serde(default)]
    pub gdrive_connected: bool,
    #[serde(default)]
    pub remote_access_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_access_url: Option<String>,
    pub cloud_drives: usize,
    pub workspaces: usize,
    pub proxies: usize,
    pub browsers: usize,
    pub mcp_servers: usize,
    pub subscriptions: usize,
    pub model_providers: usize,
    #[serde(default)]
    pub free_models: usize,
    #[serde(default)]
    pub companion_credits: usize,
    #[serde(default)]
    pub local_models: usize,
    #[serde(default)]
    pub cooled_supplies: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubSummary {
    pub total: usize,
    pub online: usize,
    pub attention: usize,
    pub by_category: BTreeMap<String, HubCategoryCount>,
    pub highlights: HubHighlights,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPresetBlueprint {
    pub id: String,
    pub category: HubCategory,
    pub subtype: String,
    pub name: String,
    pub provider: String,
    pub action_kind: String,
    pub supports_endpoint: bool,
    pub supports_mount: bool,
    pub supports_secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_subscription: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubSnapshot {
    pub schema: String,
    pub generated_at_ms: i64,
    pub rev: i64,
    pub can_manage: bool,
    pub summary: HubSummary,
    pub sources: BTreeMap<String, String>,
    pub items: Vec<HubResourceItem>,
    pub presets: Vec<HubPresetBlueprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supply_waterfall: Vec<SupplyWaterfallTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opportunities: Vec<ResourceOpportunity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resilience: Vec<SupplyHealthRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<ResourceCharter>,
}

/// Durable owner-registered custom resource record stored under
/// `resource_hub.items.v1` with key `{owner}:{id}`.
///
/// `sealed_secret` is Fernet-encrypted and bound to `(owner, purpose, id)`.
/// It is NEVER included in [`HubResourceItem`] projections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomResourceRecord {
    pub id: String,
    pub category: HubCategory,
    pub subtype: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_mode: Option<HubAccessMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_subscription: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe: Option<HubProbeSnapshot>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl CustomResourceRecord {
    pub fn storage_key(owner: i64, id: &str) -> String {
        format!("{owner}:{id}")
    }

    pub fn to_hub_item(&self, version: i64) -> HubResourceItem {
        let status = if !self.enabled {
            HubHealthStatus::Offline
        } else if let Some(probe) = &self.last_probe {
            probe.status
        } else if self.endpoint.is_some() || self.mount_path.is_some() {
            HubHealthStatus::Ready
        } else {
            HubHealthStatus::Unconfigured
        };

        let mut summary_parts = Vec::new();
        if let Some(provider) = self.provider.as_deref().filter(|s| !s.is_empty()) {
            summary_parts.push(provider.to_owned());
        }
        if let Some(sub) = self
            .linked_subscription
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            summary_parts.push(sub.to_owned());
        }
        if let Some(region) = self.region.as_deref().filter(|s| !s.is_empty()) {
            summary_parts.push(region.to_owned());
        }
        if let Some(mode) = self.access_mode {
            summary_parts.push(match mode {
                HubAccessMode::ReadOnly => "RO".to_owned(),
                HubAccessMode::ReadWrite => "RW".to_owned(),
            });
        }
        if summary_parts.is_empty() {
            if let Some(mount) = &self.mount_path {
                summary_parts.push(mount.clone());
            } else if let Some(endpoint) = &self.endpoint {
                summary_parts.push(endpoint.clone());
            } else {
                summary_parts.push(self.subtype.clone());
            }
        }

        let mut metrics = Vec::new();
        if let Some(mode) = self.access_mode {
            metrics.push(HubMetric::text(
                "Access",
                match mode {
                    HubAccessMode::ReadOnly => "Read-only",
                    HubAccessMode::ReadWrite => "Read / Write",
                },
            ));
        }
        if let Some(probe) = &self.last_probe {
            if let Some(ms) = probe.latency_ms {
                metrics.push(HubMetric::text("Latency", format!("{ms} ms")));
            }
            if let Some(code) = probe.http_status {
                metrics.push(HubMetric::text("HTTP", code.to_string()));
            }
        }
        if self.has_secret() {
            metrics.push(HubMetric::text("Credential", "Sealed").with_tone("success"));
        }

        HubResourceItem {
            id: format!("custom:{}", self.id),
            category: self.category,
            subtype: self.subtype.clone(),
            name: self.name.clone(),
            provider: self.provider.clone(),
            status,
            summary: summary_parts.join(" · "),
            location: self.region.clone().or_else(|| self.mount_path.clone()),
            endpoint: self.endpoint.clone(),
            mount_path: self.mount_path.clone(),
            access_mode: self.access_mode,
            linked_subscription: self.linked_subscription.clone(),
            metrics,
            tags: self.tags.clone(),
            notes: self.notes.clone(),
            source: HubSourceKind::CloudRegistry,
            managed: true,
            enabled: self.enabled,
            has_secret: self.has_secret(),
            version: Some(version),
            last_probe: self.last_probe.clone(),
            action: Some(HubActionHint {
                kind: "custom_item".to_owned(),
                target: Some(self.id.clone()),
            }),
            supply_tier: None,
            free_quota: None,
            meta: Some(serde_json::json!({
                "custom_id": self.id,
                "created_at_ms": self.created_at_ms,
                "updated_at_ms": self.updated_at_ms,
            })),
        }
    }

    pub fn has_secret(&self) -> bool {
        self.sealed_secret
            .as_deref()
            .is_some_and(|secret| !secret.is_empty())
    }
}

pub fn valid_item_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_' | b'.'))
}

pub fn clean_required_text(field: &str, raw: &str, max_len: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is required."));
    }
    if trimmed.len() > max_len {
        return Err(format!(
            "{field} exceeds maximum length of {max_len} bytes."
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(format!("{field} must not contain control characters."));
    }
    Ok(trimmed.to_owned())
}

pub fn clean_optional_text(
    field: &str,
    raw: Option<&str>,
    max_len: usize,
) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_len {
        return Err(format!(
            "{field} exceeds maximum length of {max_len} bytes."
        ));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{field} contains invalid control characters."));
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn clean_subtype(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > MAX_SUBTYPE_LEN {
        return Err("subtype must be 1..=64 characters.".to_owned());
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err("subtype may only contain lowercase letters, digits, '-' or '_'.".to_owned());
    }
    Ok(normalized)
}

/// Validate a resource endpoint URI and refuse embedded credentials so secrets
/// cannot be persisted in plaintext metadata.
pub fn clean_endpoint(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_ENDPOINT_LEN {
        return Err(format!(
            "endpoint exceeds maximum length of {MAX_ENDPOINT_LEN} bytes."
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("endpoint must not contain whitespace or control characters.".to_owned());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(
            "endpoint must include a scheme (e.g. https://, webdavs://, s3://, rclone://)."
                .to_owned(),
        );
    };
    let scheme_lower = scheme.to_ascii_lowercase();
    if !ALLOWED_ENDPOINT_SCHEMES.contains(&scheme_lower.as_str()) {
        return Err(format!("Unsupported endpoint scheme '{scheme_lower}'."));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("endpoint host or remote name is required.".to_owned());
    }
    if authority.contains('@') {
        return Err(
            "endpoint must not embed credentials (use the sealed secret field instead).".to_owned(),
        );
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn clean_mount_path(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_MOUNT_PATH_LEN {
        return Err(format!(
            "mount_path exceeds maximum length of {MAX_MOUNT_PATH_LEN} bytes."
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("mount_path must not contain control characters.".to_owned());
    }
    if trimmed.split(['/', '\\']).any(|segment| segment == "..") {
        return Err("mount_path must not contain parent '..' segments.".to_owned());
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn clean_tags(raw: Vec<String>) -> Result<Vec<String>, String> {
    if raw.len() > MAX_TAGS {
        return Err(format!("At most {MAX_TAGS} tags are allowed."));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > MAX_TAG_LEN {
            return Err(format!(
                "Tag exceeds maximum length of {MAX_TAG_LEN} bytes."
            ));
        }
        if trimmed.chars().any(|c| c.is_control()) {
            return Err("Tags must not contain control characters.".to_owned());
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

pub fn is_http_probeable(endpoint: &str) -> bool {
    let lower = endpoint.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub fn summarize_hub(items: &[HubResourceItem], mut highlights: HubHighlights) -> HubSummary {
    let mut by_category: BTreeMap<String, HubCategoryCount> = HubCategory::ALL
        .iter()
        .map(|cat| (cat.as_str().to_owned(), HubCategoryCount::default()))
        .collect();
    let mut total = 0usize;
    let mut online = 0usize;
    let mut attention = 0usize;

    for item in items {
        total += 1;
        let is_on = item.status.is_available();
        let needs_att = item.status.needs_attention();
        if is_on {
            online += 1;
        }
        if needs_att {
            attention += 1;
        }
        if let Some(bucket) = by_category.get_mut(item.category.as_str()) {
            bucket.total += 1;
            if is_on {
                bucket.online += 1;
            }
            if needs_att {
                bucket.attention += 1;
            }
        }
        if item.category == HubCategory::Storage
            && item.status != HubHealthStatus::Unconfigured
            && matches!(
                item.subtype.as_str(),
                "cloud_drive"
                    | "google_drive"
                    | "webdav"
                    | "s3_oss"
                    | "onedrive"
                    | "dropbox"
                    | "rclone"
                    | "nfs_smb"
            )
        {
            highlights.cloud_drives += 1;
        }
    }

    HubSummary {
        total,
        online,
        attention,
        by_category,
        highlights,
    }
}

pub fn filter_hub_items(
    items: Vec<HubResourceItem>,
    category: Option<HubCategory>,
    query: Option<&str>,
) -> Vec<HubResourceItem> {
    let needle = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_ascii_lowercase);

    items
        .into_iter()
        .filter(|item| {
            if let Some(cat) = category {
                if item.category != cat {
                    return false;
                }
            }
            let Some(q) = needle.as_deref() else {
                return true;
            };
            let matches_opt =
                |opt: Option<&str>| opt.is_some_and(|v| v.to_ascii_lowercase().contains(q));
            item.name.to_ascii_lowercase().contains(q)
                || item.id.to_ascii_lowercase().contains(q)
                || item.subtype.to_ascii_lowercase().contains(q)
                || item.summary.to_ascii_lowercase().contains(q)
                || matches_opt(item.provider.as_deref())
                || matches_opt(item.location.as_deref())
                || matches_opt(item.endpoint.as_deref())
                || matches_opt(item.mount_path.as_deref())
                || matches_opt(item.linked_subscription.as_deref())
                || matches_opt(item.notes.as_deref())
                || item.tags.iter().any(|t| t.to_ascii_lowercase().contains(q))
        })
        .collect()
}

/// Built-in quick-connect blueprints offered in the unified Resource Hub "+ Connect" modal.
pub fn builtin_presets() -> Vec<HubPresetBlueprint> {
    vec![
        HubPresetBlueprint {
            id: "opencode_free".into(),
            category: HubCategory::Subscriptions,
            subtype: "free_cli_pool".into(),
            name: "OpenCode Free Models".into(),
            provider: "OpenCode CLI (Free Quota)".into(),
            action_kind: "open_settings_subscriptions".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: Some("Free Tier · Auto-Failover".into()),
        },
        HubPresetBlueprint {
            id: "free_api_hub".into(),
            category: HubCategory::Subscriptions,
            subtype: "free_api_tier".into(),
            name: "Free API Tiers (OpenRouter :free / Gemini / Groq / ModelScope)".into(),
            provider: "Zero-Cost Model APIs".into(),
            action_kind: "open_settings_api".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: Some("Free Quota · Zero Marginal Cost".into()),
        },
        HubPresetBlueprint {
            id: "local_gpu_llm".into(),
            category: HubCategory::Compute,
            subtype: "local_llm_serve".into(),
            name: "Local / Paired GPU LLM (Ollama · vLLM · LM Studio)".into(),
            provider: "Local Self-Hosted Inference".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: Some("http://127.0.0.1:11434/v1".into()),
            mount_placeholder: None,
            default_subscription: Some("Free · Local Private".into()),
        },
        HubPresetBlueprint {
            id: "google_colab".into(),
            category: HubCategory::Compute,
            subtype: "google_colab".into(),
            name: "Google Colab (Gemini)".into(),
            provider: "Google / Gemini".into(),
            action_kind: "open_colab".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: Some("Gemini / Colab Pro".into()),
        },
        HubPresetBlueprint {
            id: "google_drive".into(),
            category: HubCategory::Storage,
            subtype: "google_drive".into(),
            name: "Google Drive".into(),
            provider: "Google One / Gemini".into(),
            action_kind: "open_gdrive".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: Some("Google One / Gemini".into()),
        },
        HubPresetBlueprint {
            id: "remote_access".into(),
            category: HubCategory::Network,
            subtype: "remote_access".into(),
            name: "Public Link & Mobile QR".into(),
            provider: "Cloudflare Tunnel / Tailscale / FRP".into(),
            action_kind: "open_remote_access".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "webdav".into(),
            category: HubCategory::Storage,
            subtype: "webdav".into(),
            name: "WebDAV Cloud Drive".into(),
            provider: "WebDAV / AList / Nextcloud".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://dav.example.com/dav/workspace".into()),
            mount_placeholder: Some("/mnt/webdav".into()),
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "s3_oss".into(),
            category: HubCategory::Storage,
            subtype: "s3_oss".into(),
            name: "S3 / OSS / R2 Bucket".into(),
            provider: "S3 / Aliyun OSS / Cloudflare R2".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("s3://my-agent-bucket/datasets".into()),
            mount_placeholder: Some("/mnt/s3-datasets".into()),
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "rclone_mount".into(),
            category: HubCategory::Storage,
            subtype: "rclone".into(),
            name: "Rclone / NFS / SMB Drive".into(),
            provider: "Rclone / Network Mount".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: false,
            endpoint_placeholder: Some("rclone://onedrive:projects".into()),
            mount_placeholder: Some("/mnt/cloud-drive".into()),
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "cloud_compute".into(),
            category: HubCategory::Compute,
            subtype: "cloud_compute".into(),
            name: "Cloud GPU / Notebook".into(),
            provider: "RunPod / Modal / Jupyter / Remote GPU".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: false,
            supports_secret: true,
            endpoint_placeholder: Some("https://gpu-cluster.example.com".into()),
            mount_placeholder: None,
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "pair_node".into(),
            category: HubCategory::Nodes,
            subtype: "paired_node".into(),
            name: "Pair Computer or Server".into(),
            provider: "Tofu Node".into(),
            action_kind: "open_wizard".into(),
            supports_endpoint: false,
            supports_mount: false,
            supports_secret: false,
            endpoint_placeholder: None,
            mount_placeholder: None,
            default_subscription: None,
        },
        HubPresetBlueprint {
            id: "network_endpoint".into(),
            category: HubCategory::Network,
            subtype: "network_endpoint".into(),
            name: "Network Route / Proxy / Service".into(),
            provider: "Custom Network".into(),
            action_kind: "custom_form".into(),
            supports_endpoint: true,
            supports_mount: false,
            supports_secret: true,
            endpoint_placeholder: Some("https://internal-api.example.com/health".into()),
            mount_placeholder: None,
            default_subscription: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_embedded_credentials_in_endpoint() {
        assert!(clean_endpoint(Some("https://user:pass@dav.example.com/files")).is_err());
        assert!(clean_endpoint(Some("ftp://example.com/a")).is_err());
        assert_eq!(
            clean_endpoint(Some("  https://dav.example.com/files  ")).unwrap(),
            Some("https://dav.example.com/files".to_owned())
        );
        assert_eq!(
            clean_endpoint(Some("s3://bucket-a/path")).unwrap(),
            Some("s3://bucket-a/path".to_owned())
        );
        assert_eq!(
            clean_endpoint(Some("rclone://gdrive:research")).unwrap(),
            Some("rclone://gdrive:research".to_owned())
        );
    }

    #[test]
    fn rejects_parent_traversal_in_mount_path() {
        assert!(clean_mount_path(Some("/mnt/../etc/passwd")).is_err());
        assert_eq!(
            clean_mount_path(Some(" /mnt/gdrive ")).unwrap(),
            Some("/mnt/gdrive".to_owned())
        );
    }

    #[test]
    fn custom_record_redacts_sealed_secret_in_projection() {
        let rec = CustomResourceRecord {
            id: "gdrive-work".into(),
            category: HubCategory::Storage,
            subtype: "google_drive".into(),
            name: "Google Drive · Work".into(),
            provider: Some("Google One".into()),
            endpoint: Some("gdrive://work".into()),
            mount_path: Some("/mnt/gdrive".into()),
            region: None,
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: Some("Gemini Advanced".into()),
            tags: vec!["cloud".into(), "drive".into()],
            notes: None,
            enabled: true,
            sealed_secret: Some("gAAAAA_TOP_SECRET_CIPHERTEXT".into()),
            last_probe: None,
            created_at_ms: 1000,
            updated_at_ms: 2000,
        };
        let item = rec.to_hub_item(3);
        let serialized = serde_json::to_string(&item).unwrap();
        assert!(!serialized.contains("TOP_SECRET"));
        assert!(item.has_secret);
        assert_eq!(item.version, Some(3));
        assert_eq!(item.status, HubHealthStatus::Ready);
    }

    #[test]
    fn summarizes_categories_and_filters_by_query() {
        let items = vec![
            CustomResourceRecord {
                id: "drive-1".into(),
                category: HubCategory::Storage,
                subtype: "webdav".into(),
                name: "Nutstore WebDAV".into(),
                provider: Some("WebDAV".into()),
                endpoint: Some("https://dav.jianguoyun.com/dav/".into()),
                mount_path: None,
                region: None,
                access_mode: Some(HubAccessMode::ReadWrite),
                linked_subscription: None,
                tags: vec!["cloud".into()],
                notes: None,
                enabled: true,
                sealed_secret: None,
                last_probe: Some(HubProbeSnapshot {
                    status: HubHealthStatus::Online,
                    probed_at_ms: 100,
                    latency_ms: Some(42),
                    http_status: Some(200),
                    detail: None,
                }),
                created_at_ms: 1,
                updated_at_ms: 1,
            }
            .to_hub_item(1),
            HubResourceItem {
                id: "colab:managed".into(),
                category: HubCategory::Compute,
                subtype: "google_colab".into(),
                name: "Google Colab".into(),
                provider: Some("Google / Gemini".into()),
                status: HubHealthStatus::Online,
                summary: "T4 GPU ready".into(),
                location: Some("Cloud".into()),
                endpoint: None,
                mount_path: None,
                access_mode: None,
                linked_subscription: Some("Gemini".into()),
                metrics: vec![],
                tags: vec!["gpu".into(), "colab".into()],
                notes: None,
                source: HubSourceKind::Colab,
                managed: false,
                enabled: true,
                has_secret: false,
                version: None,
                last_probe: None,
                action: None,
                supply_tier: None,
                free_quota: Some(true),
                meta: None,
            },
        ];
        let summary = summarize_hub(&items, HubHighlights::default());
        assert_eq!(summary.total, 2);
        assert_eq!(summary.online, 2);
        assert_eq!(summary.highlights.cloud_drives, 1);
        assert_eq!(summary.by_category["storage"].total, 1);
        assert_eq!(summary.by_category["compute"].total, 1);

        let filtered = filter_hub_items(items, Some(HubCategory::Compute), Some("gemini"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "colab:managed");
    }
}

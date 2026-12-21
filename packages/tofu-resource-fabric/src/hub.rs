//! Unified Resource Hub domain model, validation, and projection helpers.
//!
//! Pure domain layer (zero I/O): normalizes all ToFu resource classes —
//! execution nodes, local & cloud compute (including Google Colab / Gemini &
//! domestic GPU clouds), cloud drives & workspaces (Baidu Netdisk, Quark Drive,
//! Aliyun Drive, 123Pan, Nutstore WebDAV, AList/OpenList, Google Drive,
//! OneDrive, Dropbox, S3/OSS/COS/R2/MinIO), knowledge/notes/code/databases,
//! network routes/proxies/channels, and subscriptions/providers/connectors —
//! into one coherent, searchable inventory with strict secret-redaction
//! guarantees.

use crate::cloud_drive::CloudDriveDriver;
use crate::supply::{
    ResourceCharter, ResourceOpportunity, SupplyHealthRecord, SupplyTier, SupplyWaterfallTier,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const HUB_CONTRACT: &str = "tofu.resource-hub/v1";
pub const HUB_ITEMS_NAMESPACE: &str = "resource_hub.items.v1";
pub const HUB_SECRET_PURPOSE: &str = "resource_hub.item_secret";
pub const HUB_CREDENTIALS_NAMESPACE: &str = "resource_hub.credentials.v1";
pub const HUB_CREDENTIAL_SECRET_PURPOSE: &str = "resource_hub.shared_credential";

pub const MAX_CUSTOM_ITEMS_PER_OWNER: usize = 256;
pub const MAX_NAME_LEN: usize = 128;
pub const MAX_SUBTYPE_LEN: usize = 64;
pub const MAX_PROVIDER_FAMILY_LEN: usize = 64;
pub const MAX_PROVIDER_LEN: usize = 128;
pub const MAX_ENDPOINT_LEN: usize = 2048;
pub const MAX_MOUNT_PATH_LEN: usize = 1024;
pub const MAX_NOTES_LEN: usize = 1024;
pub const MAX_SUBSCRIPTION_LEN: usize = 128;
pub const MAX_REGION_LEN: usize = 64;
pub const MAX_ACCOUNT_HINT_LEN: usize = 128;
pub const MAX_TAGS: usize = 16;
pub const MAX_TAG_LEN: usize = 48;

const GIB: f64 = (1u64 << 30) as f64;

const ALLOWED_ENDPOINT_SCHEMES: &[&str] = &[
    "http",
    "https",
    "s3",
    "oss",
    "cos",
    "obs",
    "tos",
    "kodo",
    "r2",
    "gs",
    "webdav",
    "webdavs",
    "dav",
    "davs",
    "alist",
    "gdrive",
    "baidu",
    "baidupan",
    "quark",
    "alipan",
    "aliyundrive",
    "pan123",
    "115",
    "tianyi",
    "xunlei",
    "nutstore",
    "onedrive",
    "dropbox",
    "icloud",
    "rclone",
    "nfs",
    "smb",
    "sftp",
    "ssh",
    "tcp",
    "tofu",
    "postgres",
    "postgresql",
    "mysql",
    "mariadb",
    "redis",
    "rediss",
    "mongodb",
    "clickhouse",
    "sqlite",
    "docker",
    "unix",
    "git",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubCategory {
    Nodes,
    Compute,
    Storage,
    Knowledge,
    Network,
    Subscriptions,
}

impl HubCategory {
    pub const ALL: [Self; 6] = [
        Self::Nodes,
        Self::Compute,
        Self::Storage,
        Self::Knowledge,
        Self::Network,
        Self::Subscriptions,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Compute => "compute",
            Self::Storage => "storage",
            Self::Knowledge => "knowledge",
            Self::Network => "network",
            Self::Subscriptions => "subscriptions",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nodes" | "node" | "devices" | "device" => Some(Self::Nodes),
            "compute" | "gpu" | "colab" | "runtime" => Some(Self::Compute),
            "storage" | "drive" | "drives" | "cloud_drive" | "cloud_storage" | "workspace"
            | "pan" | "netdisk" => Some(Self::Storage),
            "knowledge" | "docs" | "notes" | "code" | "repo" | "git" | "database" | "db"
            | "data" | "datasets" | "academic" | "papers" => Some(Self::Knowledge),
            "network" | "net" | "proxy" | "channels" | "channel" => Some(Self::Network),
            "subscriptions" | "subscription" | "models" | "connectors" | "mcp" | "skills" => {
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
    Knowledge,
    Skills,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_drive_id: Option<String>,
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
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_name: Option<String>,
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
    #[serde(default)]
    pub domestic_drives: usize,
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
    #[serde(default)]
    pub knowledge_sources: usize,
    #[serde(default)]
    pub channels: usize,
    #[serde(default)]
    pub local_runtimes: usize,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_guide: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_family: Option<String>,
    #[serde(default)]
    pub native_browse: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<String>,
}

/// Map a Resource Center subtype onto its canonical credential-sharing family.
/// Resources in the same family automatically discover and reuse shared
/// credentials (e.g. Google Colab & Google Drive share `google`; multiple
/// S3/OSS/COS/R2 buckets share `s3_oss`; multiple NAS/WebDAV/Nutstore folders
/// share `webdav`).
pub fn provider_family_for_subtype(subtype: &str) -> &'static str {
    match subtype.trim().to_ascii_lowercase().as_str() {
        "google_colab" | "google_drive" | "gdrive" | "google" => "google",
        "s3_oss" | "s3" | "oss" | "cos" | "r2" | "minio" | "obs" | "tos" | "kodo" => "s3_oss",
        "webdav" | "nutstore" | "cn_cloud_bridge" | "dav" => "webdav",
        "alist" | "openlist" => "alist",
        "baidu_pan" | "baidupan" => "baidu_pan",
        "quark_pan" | "quark" => "quark_pan",
        "aliyun_drive" | "alipan" => "aliyun_drive",
        "pan123" => "pan123",
        "onedrive" | "sharepoint" | "microsoft" => "onedrive",
        "dropbox" => "dropbox",
        "cloud_compute" | "cn_cloud_gpu" | "cn_gpu_cloud" | "gpu_cloud" => "cloud_compute",
        "ollama" | "local_llm_serve" | "vllm" | "lmstudio" | "local_llm" => "local_llm",
        "container_runtime" | "docker" | "kubernetes" => "container_runtime",
        "feishu_docs" | "feishu" | "yuque" | "dingtalk" | "feishu_yuque" => "feishu_yuque",
        "notion" => "notion",
        "zotero_library" | "zotero" => "zotero",
        "git_forge" | "github" | "gitlab" | "gitee" | "gitea" => "git_forge",
        "model_hub" | "modelscope" | "huggingface" => "model_hub",
        "database_conn" | "postgres" | "postgresql" | "mysql" | "redis" | "qdrant" | "database" => {
            "database"
        }
        "search_api" => "search_api",
        "network_endpoint" => "network_endpoint",
        _ => "generic",
    }
}

pub fn valid_credential_id(id: &str) -> bool {
    valid_item_id(id)
}

pub fn clean_provider_family(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > MAX_PROVIDER_FAMILY_LEN {
        return Err("provider_family must be 1..=64 characters.".to_owned());
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(
            "provider_family may only contain lowercase letters, digits, '-' or '_'.".to_owned(),
        );
    }
    Ok(normalized)
}

/// Derive a safe, non-secret display hint from a credential string without ever
/// exposing passwords, secret keys, or raw short tokens.
pub fn redact_secret_hint(secret: &str) -> Option<String> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Pair formats (`email:app_password`, `AccessKeyId:SecretKey`, `user:pass`):
    // keep only the public identifier side before the first ':'.
    if let Some((left, right)) = trimmed.split_once(':') {
        let left = left.trim();
        let right = right.trim();
        if !left.is_empty()
            && !right.is_empty()
            && !left.contains('=')
            && !left.contains(';')
            && !left.eq_ignore_ascii_case("bearer")
            && !left.eq_ignore_ascii_case("basic")
        {
            let chars: Vec<char> = left.chars().collect();
            if chars.len() <= 24 {
                return Some(left.to_owned());
            }
            let head: String = chars[..8].iter().collect();
            let tail: String = chars[chars.len() - 4..].iter().collect();
            return Some(format!("{head}…{tail}"));
        }
    }
    // Recognizable structured token prefixes: reveal only prefix + last 4 chars when long.
    let chars: Vec<char> = trimmed.chars().collect();
    for prefix in [
        "ghp_",
        "gho_",
        "github_pat_",
        "hf_",
        "ms-",
        "ntn_",
        "sk-",
        "sl.",
        "alist-",
    ] {
        if trimmed.starts_with(prefix) && chars.len() >= prefix.len() + 12 {
            let tail: String = chars[chars.len() - 4..].iter().collect();
            return Some(format!("{prefix}••••{tail}"));
        }
    }
    None
}

/// Durable owner-scoped reusable credential record stored under
/// `resource_hub.credentials.v1` with key `{owner}:{id}`.
///
/// `sealed_secret` is Fernet-encrypted and bound to
/// `(owner, HUB_CREDENTIAL_SECRET_PURPOSE, id)`. It is NEVER projected to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCredentialRecord {
    pub id: String,
    pub name: String,
    pub provider_family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub sealed_secret: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl ResourceCredentialRecord {
    pub fn storage_key(owner: i64, id: &str) -> String {
        format!("{owner}:{id}")
    }

    pub fn to_summary(
        &self,
        version: i64,
        linked_resource_ids: Vec<String>,
        linked_resource_names: Vec<String>,
    ) -> ResourceCredentialSummary {
        ResourceCredentialSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            provider_family: self.provider_family.clone(),
            kind: "shared_secret".into(),
            account_hint: self.account_hint.clone(),
            notes: self.notes.clone(),
            managed: true,
            linked_resource_ids,
            linked_resource_names,
            scopes: Vec::new(),
            version: Some(version),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

/// Safe redacted summary of a shared Resource Center credential (custom secret
/// or unified Google OAuth client) projected to clients and Hub snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCredentialSummary {
    pub id: String,
    pub name: String,
    pub provider_family: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default)]
    pub managed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_resource_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_resource_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDiscoveryCandidate {
    pub id: String,
    pub category: HubCategory,
    pub subtype: String,
    pub name: String,
    pub provider: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_mode: Option<HubAccessMode>,
    #[serde(default)]
    pub already_registered: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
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
    pub credentials: Vec<ResourceCredentialSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supply_waterfall: Vec<SupplyWaterfallTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opportunities: Vec<ResourceOpportunity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resilience: Vec<SupplyHealthRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<ResourceCharter>,
}

pub fn is_domestic_drive_subtype(subtype: &str) -> bool {
    matches!(
        subtype.trim().to_ascii_lowercase().as_str(),
        "baidu_pan"
            | "quark_pan"
            | "aliyun_drive"
            | "pan123"
            | "nutstore"
            | "alist"
            | "tianyi_cloud"
            | "pan115"
            | "xunlei_pan"
            | "uc_drive"
            | "mobile_cloud"
    )
}

pub fn is_cloud_drive_subtype(subtype: &str) -> bool {
    is_domestic_drive_subtype(subtype)
        || matches!(
            subtype.trim().to_ascii_lowercase().as_str(),
            "cloud_drive"
                | "google_drive"
                | "webdav"
                | "s3_oss"
                | "onedrive"
                | "dropbox"
                | "icloud_drive"
                | "rclone"
                | "nfs_smb"
                | "local_dir"
        )
}

fn format_capacity_bytes(bytes: u64) -> String {
    let gib = (bytes as f64) / GIB;
    if gib >= 1000.0 {
        format!("{:.2} TiB", gib / 1024.0)
    } else if gib >= 10.0 {
        format!("{:.0} GiB", gib)
    } else if gib >= 1.0 {
        format!("{:.1} GiB", gib)
    } else {
        format!("{:.0} MiB", (bytes as f64) / ((1u64 << 20) as f64))
    }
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
    pub credential_id: Option<String>,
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

    pub fn cloud_driver(&self) -> Option<CloudDriveDriver> {
        CloudDriveDriver::from_subtype(&self.subtype)
    }

    /// True when the Unified Cloud File Browser and `resource_storage` tool can
    /// browse/read/write files inside this resource directly (native protocol or mount_path).
    pub fn supports_file_browser(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if self
            .mount_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            return true;
        }
        if let Some(driver) = self.cloud_driver() {
            return match driver {
                CloudDriveDriver::BaiduPan
                | CloudDriveDriver::QuarkPan
                | CloudDriveDriver::AliyunDrive
                | CloudDriveDriver::Pan123
                | CloudDriveDriver::OneDrive
                | CloudDriveDriver::Dropbox => self.has_secret(),
                CloudDriveDriver::Alist | CloudDriveDriver::WebDav => self
                    .endpoint
                    .as_deref()
                    .is_some_and(|e| !e.trim().is_empty()),
                CloudDriveDriver::S3Compat => {
                    self.endpoint.as_deref().is_some_and(|e| {
                        let lower = e.to_ascii_lowercase();
                        lower.starts_with("http://") || lower.starts_with("https://")
                    }) && self.has_secret()
                }
            };
        }
        false
    }

    pub fn to_hub_item(&self, version: i64) -> HubResourceItem {
        self.to_hub_item_with_credential(version, None)
    }

    pub fn to_hub_item_with_credential(
        &self,
        version: i64,
        credential_name: Option<&str>,
    ) -> HubResourceItem {
        let driver = self.cloud_driver();
        let browsable = self.supports_file_browser();
        let status = if !self.enabled {
            HubHealthStatus::Offline
        } else if let Some(probe) = &self.last_probe {
            probe.status
        } else if self.endpoint.is_some()
            || self.mount_path.is_some()
            || (driver.is_some() && self.has_secret())
        {
            HubHealthStatus::Ready
        } else {
            HubHealthStatus::Unconfigured
        };

        let mut summary_parts = Vec::new();
        if let Some(acct) = self
            .last_probe
            .as_ref()
            .and_then(|p| p.account_label.as_deref())
            .filter(|s| !s.is_empty())
        {
            summary_parts.push(acct.to_owned());
        } else if let Some(provider) = self.provider.as_deref().filter(|s| !s.is_empty()) {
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
        if driver.is_some() && browsable {
            summary_parts.push("Native API".to_owned());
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
            if let Some(acct) = probe.account_label.as_deref().filter(|s| !s.is_empty()) {
                metrics.push(HubMetric::text("Account", acct).with_tone("success"));
            }
            if let Some(ms) = probe.latency_ms {
                metrics.push(HubMetric::text("Latency", format!("{ms} ms")));
            }
            if let (Some(used), Some(total)) = (probe.storage_used_bytes, probe.storage_total_bytes)
            {
                if total > 0 {
                    let ratio = (used as f64 / total as f64).clamp(0.0, 1.0);
                    metrics.push(
                        HubMetric::text(
                            "Storage",
                            format!(
                                "{} / {}",
                                format_capacity_bytes(used),
                                format_capacity_bytes(total)
                            ),
                        )
                        .with_ratio(ratio),
                    );
                }
            }
        }
        if let Some(cred_name) = credential_name.filter(|s| !s.is_empty()) {
            metrics.push(
                HubMetric::text("Credential", format!("Shared · {cred_name}")).with_tone("success"),
            );
        } else if self.credential_id.is_some() {
            metrics.push(HubMetric::text("Credential", "Shared").with_tone("success"));
        } else if self.has_secret() {
            metrics.push(HubMetric::text("Credential", "Sealed").with_tone("success"));
        }

        let action = if browsable {
            Some(HubActionHint {
                kind: "browse_drive".to_owned(),
                target: Some(self.id.clone()),
            })
        } else {
            Some(HubActionHint {
                kind: "custom_item".to_owned(),
                target: Some(self.id.clone()),
            })
        };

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
            credential_id: self.credential_id.clone(),
            credential_name: credential_name.map(str::to_owned),
            version: Some(version),
            last_probe: self.last_probe.clone(),
            action,
            supply_tier: None,
            free_quota: None,
            meta: Some(serde_json::json!({
                "custom_id": self.id,
                "provider_family": provider_family_for_subtype(&self.subtype),
                "credential_id": self.credential_id,
                "native_browse": browsable,
                "cloud_driver": driver.map(CloudDriveDriver::as_str),
                "domestic_cn": is_domestic_drive_subtype(&self.subtype),
                "created_at_ms": self.created_at_ms,
                "updated_at_ms": self.updated_at_ms,
            })),
        }
    }

    pub fn has_secret(&self) -> bool {
        self.credential_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
            || self
                .sealed_secret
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
            "endpoint must include a scheme (e.g. https://, webdavs://, s3://, oss://, baidu://, quark://, alist://, rclone://)."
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
            && is_cloud_drive_subtype(&item.subtype)
        {
            highlights.cloud_drives += 1;
            if is_domestic_drive_subtype(&item.subtype) {
                highlights.domestic_drives += 1;
            }
        }
        if item.category == HubCategory::Knowledge && item.status != HubHealthStatus::Unconfigured {
            highlights.knowledge_sources += 1;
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

fn preset(
    id: &str,
    category: HubCategory,
    subtype: &str,
    name: &str,
    provider: &str,
    action_kind: &str,
) -> HubPresetBlueprint {
    HubPresetBlueprint {
        id: id.into(),
        category,
        subtype: subtype.into(),
        name: name.into(),
        provider: provider.into(),
        action_kind: action_kind.into(),
        supports_endpoint: false,
        supports_mount: false,
        supports_secret: false,
        endpoint_placeholder: None,
        mount_placeholder: None,
        default_subscription: None,
        default_endpoint: None,
        region_group: None,
        protocol: None,
        secret_label: None,
        secret_placeholder: None,
        setup_guide: None,
        console_url: None,
        provider_family: Some(provider_family_for_subtype(subtype).into()),
        native_browse: false,
        badges: Vec::new(),
    }
}

/// Built-in quick-connect blueprints offered in the unified Resource Hub "+ Connect" Resource Store.
/// Covers domestic Chinese mainstream cloud drives, global cloud drives & object storage,
/// GPU/AI compute (domestic + global + local), knowledge/note/code/database assets,
/// network/channels, and free/subscription model pools.
pub fn builtin_presets() -> Vec<HubPresetBlueprint> {
    vec![
        // ── Domestic Chinese Mainstream Cloud Drives (原生直连，免 rclone/FUSE) ──
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("baidu://netdisk".into()),
            default_endpoint: Some("baidu://netdisk".into()),
            mount_placeholder: Some("/mnt/baidu-pan".into()),
            default_subscription: Some("百度网盘 SVIP / 普通账号".into()),
            region_group: Some("cn".into()),
            protocol: Some("baidu_pan".into()),
            secret_label: Some("Access Token 或网页 Cookie (BDUSS)".into()),
            secret_placeholder: Some("粘贴百度网盘开放平台 access_token，或包含 BDUSS=... 的浏览器 Cookie".into()),
            setup_guide: Some("方式一（推荐读写）：在百度网盘开放平台获取 access_token 直接粘贴；方式二（快速浏览/下载）：登录 pan.baidu.com 后按 F12 复制请求头 Cookie（含 BDUSS）。保存后支持网页实时浏览、搜索、读取与 Agent 直接调用。".into()),
            console_url: Some("https://pan.baidu.com/union/console/applist".into()),
            native_browse: true,
            badges: vec!["国内主流".into(), "原生读写".into(), "容量实时感知".into()],
            ..preset("baidu_pan", HubCategory::Storage, "baidu_pan", "百度网盘 (Baidu Netdisk)", "百度网盘开放平台 / PC API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("quark://drive".into()),
            default_endpoint: Some("quark://drive".into()),
            mount_placeholder: Some("/mnt/quark-drive".into()),
            default_subscription: Some("夸克网盘 SVIP / 88VIP".into()),
            region_group: Some("cn".into()),
            protocol: Some("quark_pan".into()),
            secret_label: Some("夸克网盘 Cookie（加密保存）".into()),
            secret_placeholder: Some("粘贴 pan.quark.cn 浏览器请求头中的 Cookie（含 __pus / __puus）".into()),
            setup_guide: Some("打开 pan.quark.cn 并登录 → 按 F12 打开 Network（网络）→ 刷新后点任意 drive-pc.quark.cn 请求 → 复制 Request Headers 中的 Cookie 值粘贴到此。支持自动解析 TB 空间、全盘搜索、文本预览与秒传上传。".into()),
            console_url: Some("https://pan.quark.cn/".into()),
            native_browse: true,
            badges: vec!["国内主流".into(), "原生直连".into(), "88VIP 友好".into()],
            ..preset("quark_pan", HubCategory::Storage, "quark_pan", "夸克网盘 (Quark Drive)", "夸克云盘 PC API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("alipan://drive".into()),
            default_endpoint: Some("alipan://drive".into()),
            mount_placeholder: Some("/mnt/aliyun-drive".into()),
            default_subscription: Some("阿里云盘会员 / 开放平台".into()),
            region_group: Some("cn".into()),
            protocol: Some("aliyun_drive".into()),
            secret_label: Some("Open API Access Token（或 JSON {\"access_token\",\"drive_id\"}）".into()),
            secret_placeholder: Some("粘贴 openapi.alipan.com OAuth access_token".into()),
            setup_guide: Some("使用阿里云盘开放平台（openapi.alipan.com）获取的 access_token 即可零挂载直接读写资源库与备份盘，并自动探测可用空间。".into()),
            console_url: Some("https://www.alipan.com/".into()),
            native_browse: true,
            badges: vec!["国内主流".into(), "Open API".into(), "原生读写".into()],
            ..preset("aliyun_drive", HubCategory::Storage, "aliyun_drive", "阿里云盘 (Aliyun Drive)", "阿里云盘开放平台", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("pan123://drive".into()),
            default_endpoint: Some("pan123://drive".into()),
            mount_placeholder: Some("/mnt/123pan".into()),
            default_subscription: Some("123云盘开放平台".into()),
            region_group: Some("cn".into()),
            protocol: Some("pan123".into()),
            secret_label: Some("ClientID:ClientSecret 或 Access Token".into()),
            secret_placeholder: Some("clientID:clientSecret（自动换取 Token）或直接粘贴 Bearer Token".into()),
            setup_guide: Some("在 123云盘开放平台创建应用后，填入 clientID:clientSecret（系统自动换取官方 Open API Token），支持高速不限速检索与文件读写。".into()),
            console_url: Some("https://www.123pan.com/developer".into()),
            native_browse: true,
            badges: vec!["国内不限速".into(), "Open API".into(), "原生读写".into()],
            ..preset("pan123", HubCategory::Storage, "pan123", "123云盘 (123Pan)", "123云盘开放平台", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://dav.jianguoyun.com/dav/".into()),
            default_endpoint: Some("https://dav.jianguoyun.com/dav/".into()),
            mount_placeholder: Some("~/Nutstore Files".into()),
            default_subscription: Some("坚果云免费 / 专业版".into()),
            region_group: Some("cn".into()),
            protocol: Some("webdav".into()),
            secret_label: Some("坚果云账号邮箱:应用密码".into()),
            secret_placeholder: Some("you@example.com:your_app_password".into()),
            setup_guide: Some("登录坚果云网页版 → 账户信息 → 安全选项 → 第三方应用管理 → 添加应用密码，按「邮箱:应用密码」格式填入即可原生 WebDAV 实时读写。".into()),
            console_url: Some("https://www.jianguoyun.com/s/sandbox".into()),
            native_browse: true,
            badges: vec!["国内科研首选".into(), "原生 WebDAV".into()],
            ..preset("nutstore_webdav", HubCategory::Storage, "nutstore", "坚果云 (Nutstore)", "坚果云原生 WebDAV", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("http://127.0.0.1:5244".into()),
            default_endpoint: Some("http://127.0.0.1:5244".into()),
            mount_placeholder: Some("/mnt/alist".into()),
            region_group: Some("cn".into()),
            protocol: Some("alist".into()),
            secret_label: Some("管理员 Token 或 用户名:密码（公开站可留空）".into()),
            secret_placeholder: Some("alist-xxxx... 或 admin:your_password".into()),
            setup_guide: Some("一键接入本地或自建 AList / OpenList 聚合网盘网关，一次配置即可同时打通其下挂载的 百度/夸克/阿里云盘/115/天翼/迅雷/移动/PikPak/OneDrive/S3 等 40+ 网盘！".into()),
            console_url: Some("https://alist.nn.ci/".into()),
            native_browse: true,
            badges: vec!["40+ 网盘聚合".into(), "115/天翼/迅雷".into(), "原生 API".into()],
            ..preset("alist", HubCategory::Storage, "alist", "AList / OpenList 聚合网盘", "聚合 115 / 天翼 / 迅雷 / 百度 / 夸克等 40+ 网盘", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://dav.example.com/dav/115-or-tianyi".into()),
            mount_placeholder: Some("/mnt/cn-cloud-drive".into()),
            region_group: Some("cn".into()),
            protocol: Some("webdav".into()),
            secret_label: Some("WebDAV 账号:密码 或 Token（可选）".into()),
            secret_placeholder: Some("username:password（支持 115/天翼/迅雷/移动云盘 WebDAV 或本地挂载）".into()),
            setup_guide: Some("适用于 115网盘、天翼云盘、迅雷云盘、中国移动云盘、UC网盘：填入 AList/CloudDrive2 暴露的 WebDAV 地址，或直接填入本机 CloudDrive2 / rclone 挂载目录即可读写。".into()),
            native_browse: true,
            badges: vec!["国内主流".into(), "115/天翼/迅雷".into()],
            ..preset("cn_cloud_bridge", HubCategory::Storage, "webdav", "115 / 天翼 / 迅雷 / 移动云盘", "WebDAV / CloudDrive2 / 本地挂载", "custom_form")
        },

        // ── Global Cloud Drives, NAS & S3-Compatible Object Storage ──
        HubPresetBlueprint {
            default_subscription: Some("Google One / Gemini".into()),
            region_group: Some("global".into()),
            protocol: Some("google_drive".into()),
            native_browse: true,
            badges: vec!["OAuth2 PKCE".into(), "Docs 导出".into()],
            ..preset("google_drive", HubCategory::Storage, "google_drive", "Google Drive", "Google One / Drive API v3", "open_gdrive")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("onedrive://me".into()),
            default_endpoint: Some("onedrive://me".into()),
            mount_placeholder: Some("~/OneDrive".into()),
            default_subscription: Some("Microsoft 365 / OneDrive".into()),
            region_group: Some("global".into()),
            protocol: Some("onedrive".into()),
            secret_label: Some("Microsoft Graph Access Token（可选，已本地同步可留空）".into()),
            secret_placeholder: Some("粘贴 Graph OAuth access_token 或填写下方本地同步路径".into()),
            setup_guide: Some("填入 Microsoft Graph access_token 即可原生 API 浏览读写与探测容量；如已在本机安装 OneDrive 客户端，直接填本地同步目录路径亦可。".into()),
            native_browse: true,
            badges: vec!["国际主流".into(), "Graph API".into()],
            ..preset("onedrive", HubCategory::Storage, "onedrive", "OneDrive / SharePoint", "Microsoft 365 Graph API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("dropbox://me".into()),
            default_endpoint: Some("dropbox://me".into()),
            mount_placeholder: Some("~/Dropbox".into()),
            region_group: Some("global".into()),
            protocol: Some("dropbox".into()),
            secret_label: Some("Dropbox Access Token".into()),
            secret_placeholder: Some("sl.xxxx...（Dropbox App Console 生成）".into()),
            setup_guide: Some("在 Dropbox App Console 生成访问 Token，支持实时配额统计、目录浏览、搜索与读写。".into()),
            console_url: Some("https://www.dropbox.com/developers/apps".into()),
            native_browse: true,
            badges: vec!["国际主流".into(), "API v2".into()],
            ..preset("dropbox", HubCategory::Storage, "dropbox", "Dropbox", "Dropbox API v2", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://nas.local:5006/workspace".into()),
            mount_placeholder: Some("/mnt/nas-webdav".into()),
            region_group: Some("local".into()),
            protocol: Some("webdav".into()),
            secret_label: Some("用户名:密码（或 Bearer Token）".into()),
            secret_placeholder: Some("admin:app_password".into()),
            setup_guide: Some("兼容群晖 Synology、威联通 QNAP、飞牛 fnOS、极空间、绿联 NAS、Nextcloud、OwnCloud 等所有标准 WebDAV 服务。".into()),
            native_browse: true,
            badges: vec!["NAS / 私有云".into(), "RFC 4918".into()],
            ..preset("webdav", HubCategory::Storage, "webdav", "WebDAV / 私有 NAS (群晖·飞牛·Nextcloud)", "WebDAV / Synology / fnOS / Nextcloud", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://my-bucket.oss-cn-hangzhou.aliyuncs.com".into()),
            mount_placeholder: Some("/mnt/s3-datasets".into()),
            region_group: Some("cn".into()),
            protocol: Some("s3_sigv4".into()),
            secret_label: Some("AccessKeyId:SecretAccessKey".into()),
            secret_placeholder: Some("LTAI5t...:your_secret_access_key".into()),
            setup_guide: Some("内置原生 AWS SigV4 签名引擎，支持阿里云 OSS、腾讯云 COS、华为云 OBS、七牛云 Kodo、火山引擎 TOS、Cloudflare R2、AWS S3 与本地 MinIO，无需安装 s3fs 即可浏览读写对象与数据集。".into()),
            native_browse: true,
            badges: vec!["OSS/COS/R2/S3".into(), "原生 SigV4".into()],
            ..preset("s3_oss", HubCategory::Storage, "s3_oss", "对象存储 (阿里云 OSS · 腾讯 COS · R2 · S3 · MinIO)", "S3 兼容对象存储 (SigV4)", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: false,
            endpoint_placeholder: Some("rclone://remote:projects".into()),
            mount_placeholder: Some("/mnt/cloud-drive".into()),
            region_group: Some("local".into()),
            protocol: Some("mount".into()),
            setup_guide: Some("登记已挂载的 Rclone、NFS、SMB/CIFS 共享盘或本地大盘目录，Agent 可在安全边界内直接通过 resource_storage 读写。".into()),
            native_browse: true,
            badges: vec!["本地挂载".into(), "零延迟".into()],
            ..preset("rclone_mount", HubCategory::Storage, "rclone", "Rclone / NFS / SMB / 本地目录", "本地与局域网挂载存储", "custom_form")
        },

        // ── Compute & GPU Runtimes (Domestic + Global + Local) ──
        HubPresetBlueprint {
            default_subscription: Some("Gemini / Colab Pro".into()),
            region_group: Some("global".into()),
            protocol: Some("google_colab".into()),
            badges: vec!["免费 T4 GPU".into(), "免审批执行".into()],
            ..preset("google_colab", HubCategory::Compute, "google_colab", "Google Colab (Gemini GPU/TPU)", "Google / Gemini", "open_colab")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("http://127.0.0.1:11434/v1".into()),
            default_endpoint: Some("http://127.0.0.1:11434/v1".into()),
            default_subscription: Some("Free · Local Private".into()),
            region_group: Some("local".into()),
            protocol: Some("openai_compat".into()),
            secret_label: Some("API Key（本地 Ollama/LM Studio 可留空）".into()),
            secret_placeholder: Some("可选：vLLM / 私有网关 API Key".into()),
            setup_guide: Some("接入本机或局域网 GPU 服务器上的 Ollama、vLLM、LM Studio、SGLang 或 llama.cpp，探测时自动检查 /v1/models 可用模型数量。".into()),
            badges: vec!["零成本私有".into(), "自动探测模型".into()],
            ..preset("local_gpu_llm", HubCategory::Compute, "local_llm_serve", "本地 / 局域网 GPU 推理 (Ollama · vLLM · LM Studio)", "Local Self-Hosted Inference", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://region-xx.autodl.pro:xxxxx/jupyter".into()),
            region_group: Some("cn".into()),
            protocol: Some("cloud_gpu".into()),
            secret_label: Some("Jupyter Token / API Key / SSH 凭证（加密保存）".into()),
            secret_placeholder: Some("可选：JupyterLab Token 或服务 API Key".into()),
            setup_guide: Some("登记 AutoDL、恒源云、矩池云、阿里云 PAI-DSW、趋动云、仙宫云等国内云 GPU 实例地址与备注，便于 Agent 协同训练与实验。".into()),
            console_url: Some("https://www.autodl.com/console/instance/list".into()),
            badges: vec!["国内 GPU".into(), "AutoDL / PAI-DSW".into()],
            ..preset("cn_cloud_gpu", HubCategory::Compute, "cn_cloud_gpu", "国内云 GPU (AutoDL · 恒源云 · 矩池云 · PAI-DSW)", "国内弹性 GPU 算力平台", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://gpu-cluster.example.com".into()),
            region_group: Some("global".into()),
            protocol: Some("cloud_gpu".into()),
            secret_label: Some("API Key / Notebook Token".into()),
            secret_placeholder: Some("可选：RunPod / Modal / Kaggle / Jupyter Token".into()),
            setup_guide: Some("登记 RunPod、Modal、Kaggle、Vast.ai、Lambda Labs 或远程 Jupyter/Slurm 算力集群。".into()),
            badges: vec!["海外云 GPU".into(), "Serverless".into()],
            ..preset("cloud_compute", HubCategory::Compute, "cloud_compute", "海外云 GPU / Notebook (RunPod · Modal · Kaggle)", "RunPod / Modal / Kaggle / Remote GPU", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("unix:///var/run/docker.sock".into()),
            region_group: Some("local".into()),
            protocol: Some("container".into()),
            secret_label: Some("Registry / Kube Token（可选）".into()),
            setup_guide: Some("登记本机 Docker / Podman 或远程 Kubernetes 集群，便于容器化构建、沙箱运行与服务部署。".into()),
            badges: vec!["容器沙箱".into(), "Docker / K8s".into()],
            ..preset("container_runtime", HubCategory::Compute, "container_runtime", "容器与沙箱集群 (Docker · Podman · K8s)", "Container & Sandbox Runtime", "custom_form")
        },

        // ── Knowledge, Notes, Code, Datasets & Databases (知识与数据资产) ──
        HubPresetBlueprint {
            supports_mount: true,
            mount_placeholder: Some("~/Documents/Obsidian".into()),
            region_group: Some("local".into()),
            protocol: Some("mount".into()),
            setup_guide: Some("填写本地 Obsidian 仓库路径（或同步后的坚果云/iCloud 目录），Agent 可直接检索、阅读和整理双链笔记与每日日志。".into()),
            native_browse: true,
            badges: vec!["双链笔记".into(), "本地零延迟".into()],
            ..preset("obsidian_vault", HubCategory::Knowledge, "obsidian_vault", "Obsidian / Logseq 笔记库", "本地 Markdown 知识库", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://open.feishu.cn/open-apis".into()),
            default_endpoint: Some("https://open.feishu.cn/open-apis".into()),
            region_group: Some("cn".into()),
            protocol: Some("rest_api".into()),
            secret_label: Some("App Secret / User Access Token / 语雀 X-Auth-Token".into()),
            secret_placeholder: Some("加密保存 API Token".into()),
            setup_guide: Some("接入飞书云文档、语雀知识库或钉钉文档 API，将团队与个人文档沉淀纳入资源中心统一感知。".into()),
            console_url: Some("https://open.feishu.cn/app".into()),
            badges: vec!["国内协同文档".into(), "飞书 / 语雀".into()],
            ..preset("feishu_yuque_docs", HubCategory::Knowledge, "feishu_docs", "飞书云文档 / 语雀知识库", "飞书开放平台 / 语雀 API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://api.notion.com/v1/users/me".into()),
            default_endpoint: Some("https://api.notion.com/v1/users/me".into()),
            region_group: Some("global".into()),
            protocol: Some("rest_api".into()),
            secret_label: Some("Notion Integration Secret (ntn_... / secret_...)".into()),
            secret_placeholder: Some("ntn_xxxxxxxx...".into()),
            setup_guide: Some("在 Notion My Integrations 创建 Internal Integration Token 并授权页面，自动探测 API 连通性。".into()),
            console_url: Some("https://www.notion.so/profile/integrations".into()),
            badges: vec!["国际知识库".into(), "Bearer Token".into()],
            ..preset("notion_workspace", HubCategory::Knowledge, "notion", "Notion 工作空间", "Notion API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_mount: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://api.zotero.org/users/<userID>/items".into()),
            mount_placeholder: Some("~/Zotero".into()),
            region_group: Some("global".into()),
            protocol: Some("rest_api".into()),
            secret_label: Some("Zotero API Key（本地目录模式可留空）".into()),
            secret_placeholder: Some("可选：Zotero Web API Key".into()),
            setup_guide: Some("填入本机 ~/Zotero 存储目录或 Zotero Web API Key，与论文写作管线无缝衔接管理 PDF 与 BibTeX 文献库。".into()),
            console_url: Some("https://www.zotero.org/settings/keys".into()),
            native_browse: true,
            badges: vec!["科研文献".into(), "PDF / BibTeX".into()],
            ..preset("zotero_library", HubCategory::Knowledge, "zotero_library", "Zotero / 科研文献库", "Zotero Local & Web API", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://api.github.com/user".into()),
            default_endpoint: Some("https://api.github.com/user".into()),
            region_group: Some("global".into()),
            protocol: Some("git_forge".into()),
            secret_label: Some("Personal Access Token (ghp_... / Gitee Token / GitLab PAT)".into()),
            secret_placeholder: Some("ghp_xxxx... 或 Gitee/GitLab 私人令牌".into()),
            setup_guide: Some("支持 GitHub、Gitee 码云、自建 GitLab / Gitea，填入 API 地址与 PAT（加密存储），实时探测令牌有效性。".into()),
            console_url: Some("https://github.com/settings/tokens".into()),
            badges: vec!["代码托管".into(), "GitHub / Gitee".into()],
            ..preset("git_forge", HubCategory::Knowledge, "git_forge", "GitHub / Gitee 码云 / GitLab", "代码仓库与 CI 平台", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://modelscope.cn/api/v1/models".into()),
            default_endpoint: Some("https://modelscope.cn/api/v1/models".into()),
            region_group: Some("cn".into()),
            protocol: Some("model_hub".into()),
            secret_label: Some("ModelScope SDK Token 或 HuggingFace Token (hf_...)".into()),
            secret_placeholder: Some("ms-xxxx... 或 hf_xxxx...".into()),
            setup_guide: Some("接入魔搭 ModelScope（国内高速免梯）或 HuggingFace Hub，用于拉取权重、数据集、免费推理与模型发布。".into()),
            console_url: Some("https://modelscope.cn/my/myaccesstoken".into()),
            badges: vec!["模型与数据集".into(), "魔搭 / HF".into()],
            ..preset("model_dataset_hub", HubCategory::Knowledge, "model_hub", "魔搭 ModelScope / HuggingFace 数据集", "模型权重与公开数据集仓库", "custom_form")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("postgres://db.internal:5432/analytics".into()),
            region_group: Some("local".into()),
            protocol: Some("database".into()),
            secret_label: Some("数据库用户:密码 或连接凭据（加密保存，勿写在 URI 中）".into()),
            secret_placeholder: Some("username:password".into()),
            setup_guide: Some("安全登记 PostgreSQL、MySQL、Redis、ClickHouse、MongoDB 或 Qdrant/Milvus 向量库连接地址（凭据独立 Fernet 加密，绝不写入明文 URI）。".into()),
            badges: vec!["SQL / 向量库".into(), "凭据加密".into()],
            ..preset("database_conn", HubCategory::Knowledge, "database_conn", "数据库与向量库 (PG · MySQL · Redis · Qdrant)", "Structured & Vector Databases", "custom_form")
        },

        // ── Nodes & Pairing ──
        HubPresetBlueprint {
            region_group: Some("local".into()),
            badges: vec!["跨设备执行".into(), "局域网/公网".into()],
            ..preset("pair_node", HubCategory::Nodes, "paired_node", "配对电脑 / 实验室服务器", "Tofu Node", "open_wizard")
        },

        // ── Network, Tunnels & Messaging Channels ──
        HubPresetBlueprint {
            region_group: Some("global".into()),
            badges: vec!["一键穿透".into(), "手机扫码".into()],
            ..preset("remote_access", HubCategory::Network, "remote_access", "公网穿透与手机扫码连接", "Cloudflare Tunnel / Tailscale / FRP", "open_remote_access")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://internal-api.example.com/health".into()),
            region_group: Some("local".into()),
            protocol: Some("http".into()),
            secret_label: Some("Bearer Token / API Key（可选）".into()),
            setup_guide: Some("登记内部 API 网关、自定义 HTTP 服务、学校内网站点或 Webhook 地址，支持带鉴权一键健康探测。".into()),
            badges: vec!["内网服务".into(), "连通探测".into()],
            ..preset("network_endpoint", HubCategory::Network, "network_endpoint", "自定义网络服务 / API 网关 / Webhook", "Custom Network Endpoint", "custom_form")
        },

        // ── Intelligence Supply, Free Quotas & Search APIs ──
        HubPresetBlueprint {
            default_subscription: Some("Free Tier · Auto-Failover".into()),
            region_group: Some("global".into()),
            badges: vec!["$0 免费模型".into(), "自动容灾".into()],
            ..preset("opencode_free", HubCategory::Subscriptions, "free_cli_pool", "OpenCode 免费模型池", "OpenCode CLI (Free Quota)", "open_settings_subscriptions")
        },
        HubPresetBlueprint {
            default_subscription: Some("Free Quota · Zero Marginal Cost".into()),
            region_group: Some("global".into()),
            badges: vec!["零成本 API".into(), "多源互补".into()],
            ..preset("free_api_hub", HubCategory::Subscriptions, "free_api_tier", "零成本模型 API (OpenRouter :free · Gemini · Groq · ModelScope)", "Zero-Cost Model APIs", "open_settings_api")
        },
        HubPresetBlueprint {
            supports_endpoint: true,
            supports_secret: true,
            endpoint_placeholder: Some("https://api.bochaai.com/v1/web-search".into()),
            region_group: Some("cn".into()),
            protocol: Some("search_api".into()),
            secret_label: Some("Search API Key（加密保存）".into()),
            secret_placeholder: Some("sk-...（博查 Bocha / Tavily / Brave / Jina / Serper）".into()),
            setup_guide: Some("接入博查（国内中文检索）、Tavily、Brave Search、Jina Reader 或 Semantic Scholar API，强化 Agent 联网与学术检索能力。".into()),
            badges: vec!["联网搜索".into(), "博查 / Tavily".into()],
            ..preset("search_api", HubCategory::Subscriptions, "search_api", "联网搜索与学术 API (博查 · Tavily · Brave · Jina)", "Web & Academic Search API", "custom_form")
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
            clean_endpoint(Some("baidu://netdisk")).unwrap(),
            Some("baidu://netdisk".to_owned())
        );
        assert_eq!(
            clean_endpoint(Some("quark://drive")).unwrap(),
            Some("quark://drive".to_owned())
        );
        assert_eq!(
            clean_endpoint(Some("postgres://db.local:5432/main")).unwrap(),
            Some("postgres://db.local:5432/main".to_owned())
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
    fn custom_record_redacts_sealed_secret_and_projects_quota_and_browse_action() {
        let rec = CustomResourceRecord {
            id: "baidu-main".into(),
            category: HubCategory::Storage,
            subtype: "baidu_pan".into(),
            name: "百度网盘 · 主力".into(),
            provider: Some("百度网盘".into()),
            endpoint: Some("baidu://netdisk".into()),
            mount_path: None,
            region: Some("cn".into()),
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: Some("SVIP".into()),
            tags: vec!["cloud".into(), "cn".into()],
            notes: None,
            enabled: true,
            credential_id: None,
            sealed_secret: Some("gAAAAA_TOP_SECRET_CIPHERTEXT".into()),
            last_probe: Some(HubProbeSnapshot {
                status: HubHealthStatus::Online,
                probed_at_ms: 1000,
                latency_ms: Some(38),
                http_status: Some(200),
                detail: Some("Baidu Netdisk Open API connected".into()),
                account_label: Some("Rangehow · SVIP".into()),
                storage_used_bytes: Some(1_099_511_627_776),
                storage_total_bytes: Some(5_497_558_138_880),
                remote_drive_id: None,
            }),
            created_at_ms: 1000,
            updated_at_ms: 2000,
        };
        let item = rec.to_hub_item(3);
        let serialized = serde_json::to_string(&item).unwrap();
        assert!(!serialized.contains("TOP_SECRET"));
        assert!(item.has_secret);
        assert_eq!(item.version, Some(3));
        assert_eq!(item.status, HubHealthStatus::Online);
        assert_eq!(item.action.as_ref().unwrap().kind, "browse_drive");
        assert!(item
            .metrics
            .iter()
            .any(|m| m.label == "Storage" && m.ratio.is_some()));
        assert!(item
            .metrics
            .iter()
            .any(|m| m.label == "Account" && m.value == "Rangehow · SVIP"));
    }

    #[test]
    fn summarizes_six_categories_domestic_drives_and_filters_by_query() {
        let items = vec![
            CustomResourceRecord {
                id: "quark-1".into(),
                category: HubCategory::Storage,
                subtype: "quark_pan".into(),
                name: "夸克网盘".into(),
                provider: Some("Quark".into()),
                endpoint: Some("quark://drive".into()),
                mount_path: None,
                region: Some("cn".into()),
                access_mode: Some(HubAccessMode::ReadWrite),
                linked_subscription: None,
                tags: vec!["cn".into()],
                notes: None,
                enabled: true,
                credential_id: None,
                sealed_secret: Some("sealed".into()),
                last_probe: Some(HubProbeSnapshot {
                    status: HubHealthStatus::Online,
                    probed_at_ms: 100,
                    latency_ms: Some(42),
                    http_status: Some(200),
                    detail: None,
                    account_label: None,
                    storage_used_bytes: None,
                    storage_total_bytes: None,
                    remote_drive_id: None,
                }),
                created_at_ms: 1,
                updated_at_ms: 1,
            }
            .to_hub_item(1),
            CustomResourceRecord {
                id: "obsidian-notes".into(),
                category: HubCategory::Knowledge,
                subtype: "obsidian_vault".into(),
                name: "Obsidian Vault".into(),
                provider: Some("Local Markdown".into()),
                endpoint: None,
                mount_path: Some("/home/user/Obsidian".into()),
                region: None,
                access_mode: Some(HubAccessMode::ReadWrite),
                linked_subscription: None,
                tags: vec!["notes".into()],
                notes: None,
                enabled: true,
                credential_id: None,
                sealed_secret: None,
                last_probe: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            }
            .to_hub_item(1),
        ];
        let summary = summarize_hub(&items, HubHighlights::default());
        assert_eq!(summary.total, 2);
        assert_eq!(summary.online, 2);
        assert_eq!(summary.highlights.cloud_drives, 1);
        assert_eq!(summary.highlights.domestic_drives, 1);
        assert_eq!(summary.highlights.knowledge_sources, 1);
        assert_eq!(summary.by_category["storage"].total, 1);
        assert_eq!(summary.by_category["knowledge"].total, 1);

        let presets = builtin_presets();
        assert!(presets
            .iter()
            .any(|p| p.id == "baidu_pan" && p.native_browse));
        assert!(presets
            .iter()
            .any(|p| p.id == "quark_pan" && p.native_browse));
        assert!(presets
            .iter()
            .any(|p| p.id == "aliyun_drive" && p.native_browse));
        assert!(presets.iter().any(|p| p.id == "pan123" && p.native_browse));
        assert!(presets
            .iter()
            .any(|p| p.id == "nutstore_webdav" && p.native_browse));
        assert!(presets.iter().any(|p| p.id == "alist" && p.native_browse));
        assert!(presets.iter().any(|p| p.id == "obsidian_vault"));
        assert!(presets.iter().any(|p| p.id == "cn_cloud_gpu"));
        assert!(presets
            .iter()
            .all(|p| p.provider_family.as_deref().is_some_and(|f| !f.is_empty())));
    }

    #[test]
    fn shared_resource_credentials_map_families_redact_secrets_and_enable_native_browse() {
        assert_eq!(provider_family_for_subtype("google_colab"), "google");
        assert_eq!(provider_family_for_subtype("google_drive"), "google");
        assert_eq!(provider_family_for_subtype("s3_oss"), "s3_oss");
        assert_eq!(provider_family_for_subtype("nutstore"), "webdav");
        assert_eq!(provider_family_for_subtype("webdav"), "webdav");
        assert_eq!(provider_family_for_subtype("postgres"), "database");

        // Never expose secret key / password portion in account_hint.
        let s3_hint = redact_secret_hint("LTAI5tKeyId1234:SuperSecretKey9999").unwrap();
        assert_eq!(s3_hint, "LTAI5tKeyId1234");
        assert!(!s3_hint.contains("SuperSecret"));

        let webdav_hint = redact_secret_hint("alice@example.com:my-app-pass").unwrap();
        assert_eq!(webdav_hint, "alice@example.com");
        assert!(!webdav_hint.contains("my-app-pass"));

        let pat_hint = redact_secret_hint("ghp_1234567890abcdef1234567890ABCD").unwrap();
        assert_eq!(pat_hint, "ghp_••••ABCD");
        assert!(!pat_hint.contains("1234567890abcdef"));

        assert_eq!(redact_secret_hint("shortpass"), None);

        let rec = CustomResourceRecord {
            id: "oss-datasets".into(),
            category: HubCategory::Storage,
            subtype: "s3_oss".into(),
            name: "OSS Datasets".into(),
            provider: Some("Aliyun OSS".into()),
            endpoint: Some("https://datasets.oss-cn-hangzhou.aliyuncs.com".into()),
            mount_path: None,
            region: Some("cn-hangzhou".into()),
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: None,
            tags: vec![],
            notes: None,
            enabled: true,
            credential_id: Some("cred-oss-main".into()),
            sealed_secret: None,
            last_probe: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        assert!(rec.has_secret());
        assert!(rec.supports_file_browser());
        let item = rec.to_hub_item_with_credential(2, Some("Aliyun OSS Main"));
        assert_eq!(item.credential_id.as_deref(), Some("cred-oss-main"));
        assert_eq!(item.credential_name.as_deref(), Some("Aliyun OSS Main"));
        assert!(item
            .metrics
            .iter()
            .any(|m| m.label == "Credential" && m.value == "Shared · Aliyun OSS Main"));
    }
}

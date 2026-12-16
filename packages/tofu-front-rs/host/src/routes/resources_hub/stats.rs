//! Server-side structured inventory statistics for the Unified Resource Hub.
//!
//! Pure, zero-I/O aggregation over the full unfiltered `HubResourceItem` slice
//! so the frontend renders authoritative counts, health distributions, human
//! category rollups, and aggregate capacity highlights with zero client-side
//! guessing.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tofu_resource_fabric::hub::{
    HubCategory, HubHealthStatus, HubHighlights, HubResourceItem, HubSnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatsCategoryGroup {
    ComputeGpu,
    HostsSsh,
    StorageDrives,
    ServicesTools,
    DevicesRemote,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HubHealthStats {
    /// Available & operational resources (`Online` + `Ready`).
    pub online: usize,
    /// Explicit alias of `online` for health-first displays.
    pub healthy: usize,
    /// Resources needing intervention or running degraded (`Attention` + `Degraded`).
    pub attention: usize,
    /// Subset of `attention` explicitly marked `Degraded`.
    pub degraded: usize,
    /// Inactive, paused, unreachable, or not-yet-connected resources (`Offline` + `Unconfigured`).
    pub offline: usize,
    /// Subset of `offline` that have not been connected yet (`Unconfigured`).
    pub unconfigured: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HubGroupCount {
    pub total: usize,
    pub online: usize,
    pub attention: usize,
    pub offline: usize,
}

impl HubGroupCount {
    fn record(&mut self, status: HubHealthStatus) {
        self.total += 1;
        if status.is_available() {
            self.online += 1;
        } else if status.needs_attention() {
            self.attention += 1;
        } else {
            self.offline += 1;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HubStatsByCategory {
    pub compute_gpu: HubGroupCount,
    pub hosts_ssh: HubGroupCount,
    pub storage_drives: HubGroupCount,
    pub services_tools: HubGroupCount,
    pub devices_remote: HubGroupCount,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct HubHumanHighlights {
    pub gpu_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_vram_total_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_vram_free_gib: Option<f64>,
    pub mounted_drives: usize,
    pub connected_hosts: usize,
    pub running_services: usize,
    pub paired_devices: usize,
    pub remote_access_active: bool,
    pub free_models: usize,
    pub knowledge_sources: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct HubInventoryStats {
    pub total: usize,
    pub by_health: HubHealthStats,
    pub by_category: HubStatsByCategory,
    pub highlights: HubHumanHighlights,
}

pub(super) fn is_host_node_subtype(subtype: &str) -> bool {
    matches!(
        subtype.trim().to_ascii_lowercase().as_str(),
        "home_host" | "ssh_host" | "service_node" | "paired_server"
    )
}

/// Partition every resource into exactly one human-facing inventory group so
/// `sum(by_category.*.total) == total` always holds without double counting.
pub(super) fn classify_stats_group(item: &HubResourceItem) -> StatsCategoryGroup {
    match item.category {
        HubCategory::Compute => StatsCategoryGroup::ComputeGpu,
        HubCategory::Nodes => {
            if is_host_node_subtype(&item.subtype) {
                StatsCategoryGroup::HostsSsh
            } else {
                StatsCategoryGroup::DevicesRemote
            }
        }
        HubCategory::Storage | HubCategory::Knowledge => StatsCategoryGroup::StorageDrives,
        HubCategory::Subscriptions => StatsCategoryGroup::ServicesTools,
        HubCategory::Network => {
            if item.subtype.eq_ignore_ascii_case("remote_access") {
                StatsCategoryGroup::DevicesRemote
            } else {
                StatsCategoryGroup::ServicesTools
            }
        }
    }
}

fn positive_finite(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn round_1dp(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

pub(super) fn compute_inventory_stats(
    items: &[HubResourceItem],
    highlights: &HubHighlights,
) -> HubInventoryStats {
    let mut by_health = HubHealthStats::default();
    let mut by_category = HubStatsByCategory::default();

    let mut gpu_count_from_items: usize = 0;
    let mut vram_total_gib: f64 = 0.0;
    let mut vram_free_gib: f64 = 0.0;
    let mut saw_vram_free = false;
    let mut mounted_drives: usize = 0;
    let mut paired_devices: usize = 0;
    let mut remote_access_active = highlights.remote_access_active;
    let mut knowledge_sources: usize = 0;

    for item in items {
        match item.status {
            HubHealthStatus::Online | HubHealthStatus::Ready => {
                by_health.online += 1;
                by_health.healthy += 1;
            }
            HubHealthStatus::Attention => {
                by_health.attention += 1;
            }
            HubHealthStatus::Degraded => {
                by_health.attention += 1;
                by_health.degraded += 1;
            }
            HubHealthStatus::Offline => {
                by_health.offline += 1;
            }
            HubHealthStatus::Unconfigured => {
                by_health.offline += 1;
                by_health.unconfigured += 1;
            }
        }

        match classify_stats_group(item) {
            StatsCategoryGroup::ComputeGpu => by_category.compute_gpu.record(item.status),
            StatsCategoryGroup::HostsSsh => by_category.hosts_ssh.record(item.status),
            StatsCategoryGroup::StorageDrives => by_category.storage_drives.record(item.status),
            StatsCategoryGroup::ServicesTools => by_category.services_tools.record(item.status),
            StatsCategoryGroup::DevicesRemote => by_category.devices_remote.record(item.status),
        }

        if item.category == HubCategory::Compute
            && item.subtype.eq_ignore_ascii_case("gpu_accelerator")
        {
            let count = item
                .meta
                .as_ref()
                .and_then(|m| m.get("gpu_count").or_else(|| m.get("count")))
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(1);
            gpu_count_from_items = gpu_count_from_items.saturating_add(count);

            if let Some(meta) = item.meta.as_ref() {
                if let Some(total) = positive_finite(meta.get("vram_total_gib")) {
                    vram_total_gib += total;
                } else if let Some(per_dev) = positive_finite(meta.get("vram_gib_per_device")) {
                    vram_total_gib += per_dev * (count.max(1) as f64);
                }
                if let Some(free) = positive_finite(meta.get("vram_free_gib")) {
                    vram_free_gib += free;
                    saw_vram_free = true;
                }
            }
        }

        if item.category == HubCategory::Storage
            && !item.subtype.eq_ignore_ascii_case("storage_engine")
            && item.enabled
            && item.status.is_available()
        {
            mounted_drives += 1;
        }

        if item.category == HubCategory::Nodes
            && !is_host_node_subtype(&item.subtype)
            && item.enabled
            && item.status.is_available()
        {
            paired_devices += 1;
        }

        if item.category == HubCategory::Network
            && item.subtype.eq_ignore_ascii_case("remote_access")
            && item.status == HubHealthStatus::Online
        {
            remote_access_active = true;
        }

        if item.category == HubCategory::Knowledge && item.enabled && item.status.is_available() {
            knowledge_sources += 1;
        }
    }

    let gpu_count = highlights.gpu_count.max(gpu_count_from_items);
    let human_highlights = HubHumanHighlights {
        gpu_count,
        gpu_vram_total_gib: (vram_total_gib > 0.0).then(|| round_1dp(vram_total_gib)),
        gpu_vram_free_gib: saw_vram_free.then(|| round_1dp(vram_free_gib)),
        mounted_drives,
        connected_hosts: by_category.hosts_ssh.online,
        running_services: by_category.services_tools.online,
        paired_devices,
        remote_access_active,
        free_models: highlights.free_models,
        knowledge_sources,
    };

    HubInventoryStats {
        total: items.len(),
        by_health,
        by_category,
        highlights: human_highlights,
    }
}

/// Serialize `HubSnapshot` with the authoritative `stats` block attached at the
/// root and `summary.offline` + `summary.by_health` enriched in place without
/// altering any existing `tofu.resource-hub/v1` field.
pub(super) fn serialize_snapshot_with_stats(
    snapshot: HubSnapshot,
    stats: &HubInventoryStats,
) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut obj) = value {
        if let Ok(stats_val) = serde_json::to_value(stats) {
            obj.insert("stats".into(), stats_val);
        }
        if let Some(Value::Object(ref mut summary_obj)) = obj.get_mut("summary") {
            summary_obj.insert("offline".into(), json!(stats.by_health.offline));
            if let Ok(health_val) = serde_json::to_value(&stats.by_health) {
                summary_obj.insert("by_health".into(), health_val);
            }
        }
    }
    value
}

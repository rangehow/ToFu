use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tofu_resource_fabric::hub::{
    HubAccessMode, HubActionHint, HubCategory, HubHealthStatus, HubMetric, HubResourceItem,
    HubSourceKind,
};
use tofu_resource_fabric::supply::{SupplyTier, SupplyUnit};

use super::snapshot::SnapshotAccumulator;
use super::{active_storage_backend, format_gib, map_fabric_health, sanitize_proxy_url};

pub(super) fn collect_fabric_and_storage(
    routes: &NativeRoutes,
    fabric_res: Result<
        Result<(i64, tofu_resource_fabric::ResourceCenter), String>,
        RouteStorageError,
    >,
    home_disk: Option<(f64, f64)>,
    home_cpus: usize,
    acc: &mut SnapshotAccumulator,
) {
    let sources = &mut acc.sources;
    let items = &mut acc.items;
    let supply_units = &mut acc.supply_units;
    let highlights = &mut acc.highlights;
    let mut aggregate_rev = acc.aggregate_rev;
    // 1. Fabric resource center (nodes, accelerators, workspaces, services, network resources)
    let mut has_home_node = false;
    match fabric_res {
        Ok(Ok((rev, center))) => {
            sources.insert("fabric".into(), "ok".into());
            aggregate_rev = aggregate_rev.saturating_add(rev);
            let node_names: BTreeMap<String, String> = center
                .nodes
                .iter()
                .map(|n| (n.id.to_string(), n.name.clone()))
                .collect();

            for node in &center.nodes {
                let node_id = node.id.to_string();
                let is_home = node_id == "home"
                    || node
                        .roles
                        .contains(&tofu_resource_fabric::domain::NodeRole::Home);
                if is_home {
                    has_home_node = true;
                }
                let mut metrics = Vec::new();
                if let Some(compute) = &node.compute {
                    if let Some(cores) = compute.cpu_cores {
                        metrics.push(HubMetric::text("CPU", format!("{cores}C")));
                    }
                    if let Some(ram) = compute.memory_gib {
                        metrics.push(HubMetric::text("RAM", format_gib(ram)));
                    }
                    for (idx, acc) in compute.accelerators.iter().enumerate() {
                        highlights.gpu_count += acc.count as usize;
                        let vram = acc
                            .memory_gib_per_device
                            .map(|g| format!(" · {}", format_gib(g)))
                            .unwrap_or_default();
                        let label = acc.model.as_deref().unwrap_or(&acc.kind);
                        metrics.push(
                            HubMetric::text("GPU", format!("{}× {label}", acc.count))
                                .with_tone("success"),
                        );
                        items.push(HubResourceItem {
                            id: format!("gpu:{node_id}:{idx}"),
                            category: HubCategory::Compute,
                            subtype: "gpu_accelerator".into(),
                            name: format!("{}× {label}", acc.count),
                            provider: Some(node.name.clone()),
                            status: if node.online {
                                HubHealthStatus::Online
                            } else {
                                HubHealthStatus::Offline
                            },
                            summary: format!("{}{vram}", acc.kind.to_uppercase()),
                            location: Some(node.name.clone()),
                            endpoint: None,
                            mount_path: None,
                            access_mode: None,
                            linked_subscription: None,
                            metrics: vec![HubMetric::text("Node", node.name.clone())],
                            tags: vec!["gpu".into(), acc.kind.to_ascii_lowercase()],
                            notes: None,
                            source: HubSourceKind::Fabric,
                            managed: false,
                            enabled: true,
                            has_secret: false,
                            credential_id: None,
                            credential_name: None,
                            version: None,
                            last_probe: None,
                            action: Some(HubActionHint {
                                kind: "observe_node".into(),
                                target: Some(node_id.clone()),
                            }),
                            supply_tier: None,
                            free_quota: None,
                            meta: Some(json!({
                                "node_id": node_id,
                                "gpu_count": acc.count,
                                "accelerator_kind": acc.kind,
                                "model": acc.model,
                                "vram_gib_per_device": acc.memory_gib_per_device,
                                "vram_total_gib": acc
                                    .memory_gib_per_device
                                    .filter(|g| g.is_finite() && *g > 0.0)
                                    .map(|g| g * (acc.count as f64)),
                            })),
                        });
                    }
                } else if is_home && home_cpus > 0 {
                    metrics.push(HubMetric::text("CPU", format!("{home_cpus}C")));
                }

                let disk_pair = node
                    .storage
                    .as_ref()
                    .map(|s| (s.disk_total_gib, s.disk_free_gib))
                    .or(if is_home { home_disk } else { None });
                if let Some((total, free)) = disk_pair {
                    if total > 0.0 {
                        let used_ratio = ((total - free) / total).clamp(0.0, 1.0);
                        metrics.push(
                            HubMetric::text(
                                "Disk Free",
                                format!("{} / {}", format_gib(free), format_gib(total)),
                            )
                            .with_ratio(used_ratio),
                        );
                    }
                }

                let access_tags: Vec<String> = node
                    .access
                    .iter()
                    .map(|a| format!("{a:?}").to_ascii_lowercase())
                    .collect();
                let subtype = if is_home {
                    "home_host"
                } else if access_tags.iter().any(|t| t == "ssh") {
                    "ssh_host"
                } else if access_tags.iter().any(|t| t == "service") {
                    "service_node"
                } else {
                    "paired_node"
                };

                let mut summary_parts = vec![access_tags.join(" / ")];
                if !node.runtimes.is_empty() {
                    summary_parts.push(
                        node.runtimes
                            .iter()
                            .take(4)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }

                items.push(HubResourceItem {
                    id: format!("node:{node_id}"),
                    category: HubCategory::Nodes,
                    subtype: subtype.into(),
                    name: node.name.clone(),
                    provider: Some(if is_home {
                        "Tofu Home".into()
                    } else {
                        "Tofu Fabric".into()
                    }),
                    status: if node.online {
                        HubHealthStatus::Online
                    } else {
                        HubHealthStatus::Offline
                    },
                    summary: summary_parts
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                    location: Some(node_id.clone()),
                    endpoint: None,
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics,
                    tags: access_tags,
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_device".into(),
                        target: Some(if is_home {
                            "self".into()
                        } else {
                            format!("node:{node_id}")
                        }),
                    }),
                    supply_tier: None,
                    free_quota: None,
                    meta: Some(json!({
                        "node_id": node_id,
                        "is_home": is_home,
                        "runtimes": node.runtimes,
                        "cpu_cores": node.compute.as_ref().and_then(|c| c.cpu_cores).or(if is_home && home_cpus > 0 { Some(home_cpus as u32) } else { None }),
                        "memory_gib": node.compute.as_ref().and_then(|c| c.memory_gib),
                        "disk_total_gib": disk_pair.map(|(t, _)| t),
                        "disk_free_gib": disk_pair.map(|(_, f)| f),
                    })),
                });

                for res in &node.resources {
                    if res.kind == tofu_resource_fabric::domain::ResourceKind::ModelService {
                        highlights.local_models += 1;
                        supply_units.push(SupplyUnit {
                            id: format!("model_svc:{node_id}:{}", res.id),
                            label: format!("{} ({})", res.name, node.name),
                            provider: node.name.clone(),
                            tier: SupplyTier::LocalHosted,
                            runtime: Some("tofu_native".into()),
                            model_id: Some(res.name.clone()),
                            family: Some("local".into()),
                            local_only: true,
                            enabled: node.online,
                            resets_at_ms: None,
                            expires_at_ms: None,
                            used_percent: None,
                            unit_cost_usd_per_mtok: Some(0.0),
                        });
                        items.push(HubResourceItem {
                            id: format!("model_svc:{node_id}:{}", res.id),
                            category: HubCategory::Subscriptions,
                            subtype: "model_service".into(),
                            name: res.name.clone(),
                            provider: Some(node.name.clone()),
                            status: map_fabric_health(res.health),
                            summary: format!("Local / Cluster Model Service · {}", node.name),
                            location: Some(node.name.clone()),
                            endpoint: None,
                            mount_path: None,
                            access_mode: None,
                            linked_subscription: None,
                            metrics: vec![],
                            tags: res.capabilities.iter().cloned().collect(),
                            notes: None,
                            source: HubSourceKind::Fabric,
                            managed: false,
                            enabled: true,
                            has_secret: false,
                            credential_id: None,
                            credential_name: None,
                            version: None,
                            last_probe: None,
                            action: Some(HubActionHint {
                                kind: "ask_chat".into(),
                                target: Some(res.name.clone()),
                            }),
                            supply_tier: Some(SupplyTier::LocalHosted),
                            free_quota: Some(true),
                            meta: None,
                        });
                    }
                }
            }

            // Workspaces
            for ws in &center.workspaces {
                highlights.workspaces += 1;
                let primary = ws
                    .bindings
                    .iter()
                    .find(|b| b.primary)
                    .or_else(|| ws.bindings.first());
                let locations: Vec<String> = ws
                    .bindings
                    .iter()
                    .map(|b| {
                        node_names
                            .get(&b.node_id.to_string())
                            .cloned()
                            .unwrap_or_else(|| b.node_id.to_string())
                    })
                    .collect();
                let rw = ws.bindings.iter().any(|b| {
                    matches!(
                        b.mode,
                        tofu_resource_fabric::workspace::WorkspaceMode::ReadWrite
                    )
                });
                let mut metrics = vec![HubMetric::text("Bindings", ws.bindings.len().to_string())];
                if !ws.requirements.runtimes.is_empty() {
                    let rt: Vec<&str> = ws
                        .requirements
                        .runtimes
                        .iter()
                        .map(String::as_str)
                        .collect();
                    metrics.push(HubMetric::text("Runtimes", rt.join(", ")));
                }
                items.push(HubResourceItem {
                    id: format!("workspace:{}", ws.id),
                    category: HubCategory::Storage,
                    subtype: "workspace".into(),
                    name: ws.name.clone(),
                    provider: Some("Tofu Workspace".into()),
                    status: HubHealthStatus::Online,
                    summary: format!("Distributed Workspace · {}", locations.join(", ")),
                    location: Some(locations.join(", ")),
                    endpoint: primary.filter(|b| !b.uri.is_empty()).map(|b| b.uri.clone()),
                    mount_path: None,
                    access_mode: Some(if rw {
                        HubAccessMode::ReadWrite
                    } else {
                        HubAccessMode::ReadOnly
                    }),
                    linked_subscription: None,
                    metrics,
                    tags: vec!["workspace".into()],
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "ask_chat".into(),
                        target: primary
                            .filter(|b| !b.uri.is_empty())
                            .map(|b| b.uri.clone())
                            .or_else(|| Some(ws.name.clone())),
                    }),
                    supply_tier: None,
                    free_quota: None,
                    meta: Some(json!({ "workspace_id": ws.id.to_string() })),
                });
            }

            // Network resources (named services & public web shares)
            for net in &center.network_resources {
                let online_providers = net.providers.iter().filter(|p| p.online).count();
                let status = if online_providers > 0 || !net.access.is_empty() {
                    HubHealthStatus::Online
                } else {
                    HubHealthStatus::Offline
                };
                items.push(HubResourceItem {
                    id: format!("network:{:?}:{}", net.kind, net.id).to_ascii_lowercase(),
                    category: HubCategory::Network,
                    subtype: format!("{:?}", net.kind).to_ascii_lowercase(),
                    name: net.name.clone(),
                    provider: Some("Tofu Network".into()),
                    status,
                    summary: if online_providers > 0 {
                        format!("{online_providers} online route(s)")
                    } else {
                        net.address.clone()
                    },
                    location: None,
                    endpoint: Some(net.address.clone()),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics: if online_providers > 0 {
                        vec![HubMetric::text("Providers", online_providers.to_string())]
                    } else {
                        vec![]
                    },
                    tags: vec!["fabric_network".into()],
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "ask_chat".into(),
                        target: Some(net.address.clone()),
                    }),
                    supply_tier: None,
                    free_quota: None,
                    meta: None,
                });
            }
        }
        Ok(Err(_)) | Err(_) => {
            sources.insert("fabric".into(), "degraded".into());
        }
    }

    if !has_home_node {
        let mut metrics = Vec::new();
        if home_cpus > 0 {
            metrics.push(HubMetric::text("CPU", format!("{home_cpus}C")));
        }
        if let Some((total, free)) = home_disk {
            if total > 0.0 {
                metrics.push(
                    HubMetric::text(
                        "Disk Free",
                        format!("{} / {}", format_gib(free), format_gib(total)),
                    )
                    .with_ratio(((total - free) / total).clamp(0.0, 1.0)),
                );
            }
        }
        items.push(HubResourceItem {
            id: "node:home".into(),
            category: HubCategory::Nodes,
            subtype: "home_host".into(),
            name: "Tofu Home".into(),
            provider: Some("Local Host".into()),
            status: HubHealthStatus::Online,
            summary: "Primary Tofu Home host".into(),
            location: Some("local".into()),
            endpoint: None,
            mount_path: None,
            access_mode: None,
            linked_subscription: None,
            metrics,
            tags: vec!["local".into(), "home".into()],
            notes: None,
            source: HubSourceKind::Fabric,
            managed: false,
            enabled: true,
            has_secret: false,
            credential_id: None,
            credential_name: None,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_device".into(),
                target: Some("self".into()),
            }),
            supply_tier: None,
            free_quota: None,
            meta: Some(json!({
                "is_home": true,
                "cpu_cores": (home_cpus > 0).then_some(home_cpus),
                "disk_total_gib": home_disk.map(|(t, _)| t),
                "disk_free_gib": home_disk.map(|(_, f)| f),
            })),
        });
    }

    // 2. Local Storage Engine capacity card (TofuDB / SQLite)
    {
        let backend = active_storage_backend();
        let mut metrics = vec![HubMetric::text("Engine", backend)];
        let summary = if let Some((total, free)) = home_disk {
            if total > 0.0 {
                let ratio = ((total - free) / total).clamp(0.0, 1.0);
                metrics.push(
                    HubMetric::text(
                        "Free",
                        format!("{} / {}", format_gib(free), format_gib(total)),
                    )
                    .with_ratio(ratio),
                );
                format!("{backend} · {} free", format_gib(free))
            } else {
                format!("{backend} local storage engine")
            }
        } else {
            format!("{backend} local storage engine")
        };
        items.push(HubResourceItem {
            id: "storage:home-engine".into(),
            category: HubCategory::Storage,
            subtype: "storage_engine".into(),
            name: format!("Home Storage ({backend})"),
            provider: Some("Tofu Home".into()),
            status: HubHealthStatus::Online,
            summary,
            location: Some("Tofu Home".into()),
            endpoint: None,
            mount_path: Some(routes.data_dir().to_string_lossy().into_owned()),
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: None,
            metrics,
            tags: vec!["local".into(), "database".into()],
            notes: None,
            source: HubSourceKind::Database,
            managed: false,
            enabled: true,
            has_secret: false,
            credential_id: None,
            credential_name: None,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_settings_tab".into(),
                target: Some("database".into()),
            }),
            supply_tier: None,
            free_quota: None,
            meta: Some(json!({ "backend": backend })),
        });
        sources.insert("database".into(), "ok".into());
    }

    acc.aggregate_rev = aggregate_rev;
}

pub(super) fn collect_browsers_and_proxies<E>(
    routes: &NativeRoutes,
    browser_res: Result<Value, E>,
    acc: &mut SnapshotAccumulator,
) {
    let sources = &mut acc.sources;
    let items = &mut acc.items;
    let highlights = &mut acc.highlights;
    // 4. Connected Browser Extensions
    match browser_res {
        Ok(val) => {
            sources.insert("browser".into(), "ok".into());
            if let Some(clients) = val.get("clients").and_then(Value::as_array) {
                for client in clients {
                    highlights.browsers += 1;
                    let cid = client
                        .get("client_id")
                        .and_then(Value::as_str)
                        .unwrap_or("browser");
                    let name = client
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Browser Extension");
                    let profile = client
                        .get("profile")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let display = match profile {
                        Some(p) => format!("{name} · {p}"),
                        None => name.to_owned(),
                    };
                    let caps: Vec<String> = client
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    items.push(HubResourceItem {
                        id: format!("browser:{cid}"),
                        category: HubCategory::Nodes,
                        subtype: "browser_extension".into(),
                        name: display,
                        provider: Some("Browser Bridge".into()),
                        status: HubHealthStatus::Online,
                        summary: if caps.is_empty() {
                            "Live browser session".into()
                        } else {
                            format!("Capabilities: {}", caps.join(", "))
                        },
                        location: Some("Extension".into()),
                        endpoint: None,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: None,
                        metrics: client
                            .get("ext_version")
                            .and_then(Value::as_str)
                            .map(|v| vec![HubMetric::text("Version", v)])
                            .unwrap_or_default(),
                        tags: vec!["browser".into()],
                        notes: None,
                        source: HubSourceKind::Browser,
                        managed: false,
                        enabled: true,
                        has_secret: false,
                        credential_id: None,
                        credential_name: None,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_device".into(),
                            target: Some(format!("browser:{cid}")),
                        }),
                        supply_tier: None,
                        free_quota: None,
                        meta: None,
                    });
                }
            }
        }
        Err(_) => {
            sources.insert("browser".into(), "degraded".into());
        }
    }

    // 5. Network Proxies & Bypass config (secrets stripped)
    {
        let saved = tofu_core_utils::server_config::read_saved(&routes.config_dir());
        let bypass_count = saved
            .get("proxy_bypass_domains")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if let Some(pool) = saved.get("proxy_pool").and_then(Value::as_array) {
            for (idx, entry) in pool.iter().enumerate() {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let url_raw = obj.get("url").and_then(Value::as_str).unwrap_or("");
                if url_raw.trim().is_empty() {
                    continue;
                }
                highlights.proxies += 1;
                let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Proxy Route");
                let scope = obj.get("scope").and_then(Value::as_str).unwrap_or("global");
                let clean_url = sanitize_proxy_url(url_raw);
                let id_seg = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("pool-{idx}"));
                let mut metrics = vec![HubMetric::text("Scope", scope)];
                if bypass_count > 0 {
                    metrics.push(HubMetric::text("Bypass", format!("{bypass_count} domains")));
                }
                items.push(HubResourceItem {
                    id: format!("proxy:{id_seg}"),
                    category: HubCategory::Network,
                    subtype: "proxy_pool".into(),
                    name: name.to_owned(),
                    provider: Some("Outbound Proxy".into()),
                    status: if enabled {
                        HubHealthStatus::Online
                    } else {
                        HubHealthStatus::Offline
                    },
                    summary: format!("Proxy · {scope}"),
                    location: Some(scope.to_owned()),
                    endpoint: Some(clean_url),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics,
                    tags: vec!["proxy".into(), "network".into()],
                    notes: None,
                    source: HubSourceKind::NetworkConfig,
                    managed: false,
                    enabled,
                    has_secret: obj
                        .get("password")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()),
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("network".into()),
                    }),
                    supply_tier: None,
                    free_quota: None,
                    meta: None,
                });
            }
        } else if let Some(cfg) = saved.get("proxy_config").and_then(Value::as_object) {
            let url_raw = cfg
                .get("url")
                .or_else(|| cfg.get("https_proxy"))
                .or_else(|| cfg.get("http_proxy"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !url_raw.trim().is_empty() {
                highlights.proxies += 1;
                items.push(HubResourceItem {
                    id: "proxy:default".into(),
                    category: HubCategory::Network,
                    subtype: "proxy_pool".into(),
                    name: "Default Outbound Proxy".into(),
                    provider: Some("Outbound Proxy".into()),
                    status: HubHealthStatus::Online,
                    summary: "Server outbound proxy".into(),
                    location: Some("global".into()),
                    endpoint: Some(sanitize_proxy_url(url_raw)),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics: if bypass_count > 0 {
                        vec![HubMetric::text("Bypass", format!("{bypass_count} domains"))]
                    } else {
                        vec![]
                    },
                    tags: vec!["proxy".into(), "network".into()],
                    notes: None,
                    source: HubSourceKind::NetworkConfig,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("network".into()),
                    }),
                    supply_tier: None,
                    free_quota: None,
                    meta: None,
                });
            }
        }
        sources.insert("network_config".into(), "ok".into());
    }
}

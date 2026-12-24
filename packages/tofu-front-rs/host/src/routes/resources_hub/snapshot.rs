use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    browser, colab, devices, gdrive, load_owner_supply_health, mcp, now_millis, parse_query_pairs,
    remote_access, v4_bad_request, v4_conditional_read_response, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::Value;
use std::collections::BTreeMap;
use tofu_resource_fabric::hub::{
    builtin_presets, filter_hub_items, summarize_hub, HubActionHint, HubCategory, HubHealthStatus,
    HubHighlights, HubMetric, HubResourceItem, HubSnapshot, HubSourceKind, HUB_CONTRACT,
};
use tofu_resource_fabric::supply::{
    build_waterfall_with_credentials, ResourceOpportunity, SupplyUnit,
};

use super::charter_supply::{load_charter, load_routing_doc};
use super::credentials::{
    build_credential_summaries, credential_name_map, list_credential_records,
};
use super::custom_items::list_custom_records;
use super::snapshot_infra::{collect_browsers_and_proxies, collect_fabric_and_storage};
use super::snapshot_services::collect_cloud_services;
use super::snapshot_supply::collect_model_supply;
use super::stats::{compute_inventory_stats, serialize_snapshot_with_stats};
use super::{cloud_ops, require_read_owner, stat_home_disk};

#[derive(Default)]
pub(super) struct SnapshotAccumulator {
    pub(super) sources: BTreeMap<String, String>,
    pub(super) items: Vec<HubResourceItem>,
    pub(super) supply_units: Vec<SupplyUnit>,
    pub(super) highlights: HubHighlights,
    pub(super) aggregate_rev: i64,
    pub(super) known_credentials: Option<BTreeMap<String, Vec<String>>>,
}

pub(super) async fn handle_snapshot(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };

    let mut category_filter: Option<HubCategory> = None;
    let mut query_filter: Option<String> = None;
    for (k, v) in parse_query_pairs(query) {
        match k.as_str() {
            "category" if !v.trim().is_empty() && v.trim() != "all" => {
                match HubCategory::parse(&v) {
                    Some(cat) => category_filter = Some(cat),
                    None => {
                        return v4_bad_request(
                            method,
                            "Unknown resource hub category filter.",
                            path,
                            request_id,
                        );
                    }
                }
            }
            "q" if !v.trim().is_empty() => query_filter = Some(v),
            _ => {}
        }
    }

    let data_dir = routes.data_dir();
    let (
        fabric_res,
        custom_res,
        creds_res,
        colab_res,
        gdrive_res,
        remote_res,
        browser_res,
        routing_res,
        charter_pair,
        health_ledger,
        knowledge_item,
        channel_items,
        mcp_cfg,
        home_disk_res,
    ) = tokio::join!(
        devices::fabric::hub_resource_center(routes, owner),
        list_custom_records(routes, owner),
        list_credential_records(routes, owner),
        colab::hub_summary(routes, owner),
        gdrive::hub_summary(routes, owner),
        remote_access::hub_summary(routes, owner),
        browser::bridge_status(routes, owner),
        load_routing_doc(routes, principal, owner),
        load_charter(routes, owner, None),
        load_owner_supply_health(routes, owner),
        cloud_ops::collect_knowledge_item(routes, owner),
        cloud_ops::collect_channel_items(routes, owner),
        mcp::load_config_async(routes, owner),
        crate::spawn_blocking(move || stat_home_disk(&data_dir)),
    );
    let (global_charter, _) = charter_pair.unwrap_or_else(|_| {
        (
            tofu_resource_fabric::supply::ResourceCharter::global_default(now_millis()),
            false,
        )
    });
    let now_ms = now_millis();
    let routing_rev = routing_res
        .as_ref()
        .ok()
        .and_then(|(rev, _)| u64::try_from(*rev).ok())
        .unwrap_or(0);
    let live_supply_records = routes
        .snapshot_live_supply_health(owner, &crate::routes::tenant_id_str(principal), routing_rev)
        .await;
    let mut health_ledger = health_ledger;
    merge_live_scope_records_into_ledger(&mut health_ledger, &live_supply_records, now_ms);

    let mut acc = SnapshotAccumulator::default();

    let home_disk = home_disk_res.ok().flatten();
    let home_cpus = std::thread::available_parallelism()
        .ok()
        .map(|n| n.get())
        .unwrap_or(0);

    let colab_summary_clone = colab_res.as_ref().ok().cloned();
    let gdrive_summary_clone = gdrive_res.as_ref().ok().map(|g| gdrive::GdriveHubSummary {
        configured: g.configured,
        connected: g.connected,
        pending: g.pending,
        access_scope: g.access_scope,
        account_email: g.account_email.clone(),
        storage_usage_bytes: g.storage_usage_bytes,
        storage_limit_bytes: g.storage_limit_bytes,
    });
    collect_fabric_and_storage(routes, fabric_res, home_disk, home_cpus, &mut acc);
    collect_cloud_services(colab_res, gdrive_res, remote_res, &mut acc);
    collect_browsers_and_proxies(routes, browser_res, &mut acc);
    collect_model_supply(
        routes,
        owner,
        principal,
        routing_res,
        &global_charter,
        &health_ledger,
        now_ms,
        &mut acc,
    )
    .await;

    let SnapshotAccumulator {
        mut sources,
        mut items,
        supply_units,
        mut highlights,
        mut aggregate_rev,
        known_credentials,
    } = acc;

    // 7. MCP Connectors (including cloud drive / external tool MCPs)
    if let Some(mcp_cfg) = mcp_cfg {
        sources.insert("mcp".into(), "ok".into());
        for (name, val) in &mcp_cfg {
            let Some(obj) = val.as_object() else {
                continue;
            };
            highlights.mcp_servers += 1;
            let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let transport = obj
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio");
            let desc = obj
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            items.push(HubResourceItem {
                id: format!("mcp:{name}"),
                category: HubCategory::Subscriptions,
                subtype: "mcp_server".into(),
                name: name.clone(),
                provider: Some("MCP Connector".into()),
                status: if enabled {
                    HubHealthStatus::Ready
                } else {
                    HubHealthStatus::Offline
                },
                summary: desc
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("MCP ({transport})")),
                location: Some(transport.to_owned()),
                endpoint: None,
                mount_path: None,
                access_mode: None,
                linked_subscription: None,
                metrics: vec![HubMetric::text("Transport", transport)],
                tags: vec!["mcp".into(), transport.to_ascii_lowercase()],
                notes: None,
                source: HubSourceKind::Mcp,
                managed: false,
                enabled,
                has_secret: false,
                credential_id: None,
                credential_name: None,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_settings_tab".into(),
                    target: Some("mcp".into()),
                }),
                supply_tier: None,
                free_quota: None,
                meta: None,
            });
        }
    }

    let stored_creds = creds_res.unwrap_or_default();
    let cred_names = credential_name_map(&stored_creds);
    let custom_records_for_creds = custom_res.as_ref().ok().cloned().unwrap_or_default();

    // 8. Owner-registered custom resources (Baidu/Quark/Aliyun/123Pan/Nutstore/AList/WebDAV/S3/OSS/OneDrive/Dropbox/Cloud GPU/Knowledge/DB/Network)
    match custom_res {
        Ok(records) => {
            sources.insert("cloud_registry".into(), "ok".into());
            for (record, version) in records {
                aggregate_rev = aggregate_rev.saturating_add(version);
                let cname = record
                    .credential_id
                    .as_deref()
                    .and_then(|id| cred_names.get(id))
                    .map(String::as_str);
                items.push(record.to_hub_item_with_credential(version, cname));
            }
        }
        Err(_) => {
            sources.insert("cloud_registry".into(), "degraded".into());
        }
    }

    for (_, ver) in &stored_creds {
        aggregate_rev = aggregate_rev.saturating_add(*ver);
    }
    let credentials = build_credential_summaries(
        routes,
        owner,
        &stored_creds,
        &custom_records_for_creds,
        colab_summary_clone.as_ref(),
        gdrive_summary_clone.as_ref(),
    )
    .await;

    // 9. Tofu Knowledge Base (local document & paper RAG library)
    if let Some(kb) = knowledge_item {
        sources.insert("knowledge".into(), "ok".into());
        items.push(kb);
    }

    // 10. Messaging & Collaboration Channels (WeChat / WeCom / QQ / GitHub)
    if !channel_items.is_empty() {
        sources.insert("channels".into(), "ok".into());
        highlights.channels += channel_items.len();
        items.extend(channel_items);
    }

    let active_incidents = health_ledger.active_incidents(now_ms);
    highlights.cooled_supplies = active_incidents.len();
    let supply_waterfall = build_waterfall_with_credentials(
        &supply_units,
        &health_ledger,
        known_credentials.as_ref(),
        now_ms,
    );

    let mut opportunities: Vec<ResourceOpportunity> = Vec::new();
    if !active_incidents.is_empty() {
        opportunities.push(ResourceOpportunity {
            id: "resilience:cooled".into(),
            kind: "failover_active".into(),
            title: format!(
                "{} free/external route(s) cooling — automatic failover active",
                active_incidents.len()
            ),
            detail: "Circuit breaker is skipping degraded free sources and seamlessly falling back to healthy tiers until recovery.".into(),
            tone: "warn".into(),
            action_kind: Some("reset_supply_health".into()),
            action_target: None,
        });
    }
    if highlights.free_models > 0 {
        opportunities.push(ResourceOpportunity {
            id: "free:models_ready".into(),
            kind: "free_ready".into(),
            title: format!("{} zero-cost free model route(s) active", highlights.free_models),
            detail: format!(
                "Strategy '{}' lets Leads route bulk/coding Workers to free pools first with lossless native failover.",
                global_charter.strategy.as_str()
            ),
            tone: "accent".into(),
            action_kind: None,
            action_target: None,
        });
    } else {
        opportunities.push(ResourceOpportunity {
            id: "free:unlock_opencode".into(),
            kind: "unconfigured_free".into(),
            title: "Unlock free Worker models (OpenCode CLI / :free APIs / Local GPU)".into(),
            detail: "Connect OpenCode CLI, OpenRouter :free, Gemini Free, Groq, ModelScope, or local Ollama to run routine Workers at $0.".into(),
            tone: "info".into(),
            action_kind: Some("open_settings_tab".into()),
            action_target: Some("subscriptions".into()),
        });
    }
    if !highlights.colab_connected {
        opportunities.push(ResourceOpportunity {
            id: "free:colab_gpu".into(),
            kind: "unconfigured_free".into(),
            title: "Connect Google Colab for free T4 / L4 / A100 GPU".into(),
            detail: "Once connected, both Leads and Workers can offload ML/Python compute directly via resource_execute.".into(),
            tone: "info".into(),
            action_kind: Some("open_colab".into()),
            action_target: None,
        });
    }
    if highlights.companion_credits > 0 {
        opportunities.push(ResourceOpportunity {
            id: "credit:linked".into(),
            kind: "companion_credit".into(),
            title: format!("{} companion API credit pool(s) linked", highlights.companion_credits),
            detail: "Configured as automatic overflow capacity right after primary subscriptions before paid BYO APIs.".into(),
            tone: "accent".into(),
            action_kind: Some("open_settings_tab".into()),
            action_target: Some("subscriptions".into()),
        });
    }

    // Compute summary and structured inventory stats on the full unfiltered
    // inventory so counts and health ratios remain truthful under any filter.
    let summary = summarize_hub(&items, highlights);
    let stats = compute_inventory_stats(&items, &summary.highlights);
    if summary.highlights.domestic_drives == 0 && summary.highlights.cloud_drives == 0 {
        opportunities.push(ResourceOpportunity {
            id: "storage:connect_cn_drives".into(),
            kind: "unconfigured_free".into(),
            title: "Connect Baidu Netdisk, Quark Drive, Aliyun Drive, Nutstore, or AList".into(),
            detail: "Zero-rclone native cloud-drive integration unlocks live quota bars, in-app file browsing, and direct Agent search/read/write via resource_storage.".into(),
            tone: "info".into(),
            action_kind: Some("open_connect".into()),
            action_target: Some("storage".into()),
        });
    }
    let filtered = filter_hub_items(items, category_filter, query_filter.as_deref());
    let can_manage = principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE));

    let snapshot = HubSnapshot {
        schema: HUB_CONTRACT.into(),
        generated_at_ms: now_ms,
        rev: aggregate_rev,
        can_manage,
        summary,
        sources,
        items: filtered,
        presets: builtin_presets(),
        credentials,
        supply_waterfall,
        opportunities,
        resilience: active_incidents,
        charter: Some(global_charter),
    };
    let value = serialize_snapshot_with_stats(snapshot, &stats);
    v4_conditional_read_response(method, headers, &value, request_id)
}

/// Merge live [`ScopeHealthRecord`]s from `tofu-engine` + API
/// [`SupplyHealthAuthority`] into the hub's [`SupplyHealthLedger`] view so
/// transient cooldowns, Half-Open probes, NeedsAttention auth/model faults, and
/// proactive OAuth quota exhaustions render truthfully alongside durable rows.
fn merge_live_scope_records_into_ledger(
    ledger: &mut tofu_resource_fabric::supply::SupplyHealthLedger,
    records: &[tofu_model_routing::resilience::ScopeHealthRecord],
    now_ms: i64,
) {
    use tofu_model_routing::resilience::{FailureClass, ScopeHealthStatus};
    use tofu_resource_fabric::supply::{
        SupplyFailureClass, SupplyHealthRecord, SupplyHealthStatus,
    };

    for rec in records {
        let status = match rec.status {
            ScopeHealthStatus::Healthy => continue,
            ScopeHealthStatus::Cooling | ScopeHealthStatus::HalfOpenProbing => {
                SupplyHealthStatus::Cooled
            }
            ScopeHealthStatus::Exhausted => SupplyHealthStatus::Exhausted,
            ScopeHealthStatus::NeedsAttention => match rec.failure_class {
                Some(FailureClass::ModelUnsupported) => SupplyHealthStatus::Evicted,
                _ => SupplyHealthStatus::Attention,
            },
        };
        let failure_class = rec.failure_class.map(|c| match c {
            FailureClass::RateLimitBurst => SupplyFailureClass::RateLimited,
            FailureClass::QuotaExhausted => SupplyFailureClass::QuotaExhausted,
            FailureClass::ModelUnsupported => SupplyFailureClass::ModelRemoved,
            FailureClass::AuthInvalid | FailureClass::PermissionOrRegion => {
                SupplyFailureClass::AuthOrPolicy
            }
            FailureClass::EmptyOrMalformed => SupplyFailureClass::QualityOrEmpty,
            _ => SupplyFailureClass::TransportOrProcess,
        });
        let supply_id = rec.scope.canonical_id();
        let cooled_until_ms = rec
            .unavailable_until_ms
            .and_then(|ms| i64::try_from(ms).ok());
        let updated_at_ms = i64::try_from(rec.updated_at_ms).unwrap_or(now_ms);
        let should_insert = match ledger.entries.get(&supply_id) {
            None => true,
            Some(existing) => {
                updated_at_ms > existing.updated_at_ms
                    || cooled_until_ms
                        .zip(existing.cooled_until_ms)
                        .is_some_and(|(a, b)| a > b)
            }
        };
        if should_insert {
            ledger.entries.insert(
                supply_id.clone(),
                SupplyHealthRecord {
                    supply_id,
                    status,
                    failure_class,
                    detail: rec.detail.clone(),
                    consecutive_failures: rec.consecutive_failures,
                    cooled_until_ms,
                    last_failure_at_ms: rec.last_failure_at_ms.and_then(|v| i64::try_from(v).ok()),
                    last_success_at_ms: rec.last_success_at_ms.and_then(|v| i64::try_from(v).ok()),
                    updated_at_ms,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot_supply::append_provider_supply_from_doc;
    use super::*;
    use serde_json::json;
    use tofu_resource_fabric::supply::{SupplyHealthLedger, SupplyTier};

    #[test]
    fn known_credential_projection_keeps_provider_healthy_with_untouched_sibling() {
        let doc = json!({
            "providers": [
                { "provider_id": "prov_a", "name": "Provider A", "enabled": true }
            ],
            "provider_accesses": [
                { "provider_access_id": "pa_a", "provider_id": "prov_a", "enabled": true }
            ],
            "credentials": [
                { "credential_id": "cred_1", "provider_access_id": "pa_a", "kind": "api_key", "enabled": true },
                { "credential_id": "cred_2", "provider_access_id": "pa_a", "kind": "api_key", "enabled": true }
            ]
        });
        let mut acc = SnapshotAccumulator::default();
        append_provider_supply_from_doc(&doc, &mut acc);
        let known = acc
            .known_credentials
            .as_ref()
            .expect("known credentials populated during supply projection");
        let units = &acc.supply_units;
        let mut ledger = SupplyHealthLedger::default();
        let now_ms = 1_000_000_i64;
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_1", ""),
            "exhausted",
            Some(now_ms + 86_400_000),
            now_ms,
        );

        let wf_partial =
            build_waterfall_with_credentials(units, &ledger, Some(known), now_ms + 1_000);
        let paid_partial = wf_partial
            .iter()
            .find(|t| t.tier == SupplyTier::PaidByo)
            .expect("paid tier");
        assert_eq!(paid_partial.healthy, 1);
        assert_eq!(paid_partial.cooled, 0);

        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_2", ""),
            "exhausted",
            Some(now_ms + 86_400_000),
            now_ms,
        );
        let wf_all = build_waterfall_with_credentials(units, &ledger, Some(known), now_ms + 1_000);
        let paid_all = wf_all
            .iter()
            .find(|t| t.tier == SupplyTier::PaidByo)
            .expect("paid tier");
        assert_eq!(paid_all.healthy, 0);
        assert_eq!(paid_all.cooled, 1);
    }
}

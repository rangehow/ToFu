use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, oauth, oauth_accounts, oauth_ext, NativeRoutes, RouteStorageError,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tofu_model_routing::subscriptions::{
    classify_provider, known_plan_subscription_ids, ProviderRole,
};
use tofu_resource_fabric::hub::{
    HubActionHint, HubCategory, HubHealthStatus, HubMetric, HubResourceItem, HubSourceKind,
};
use tofu_resource_fabric::supply::{
    is_local_hosted_provider, is_zero_cost_offering, ResourceCharter, SupplyHealthLedger,
    SupplyTier, SupplyUnit,
};

use super::charter_supply::read_opencode_free_catalog;
use super::sanitize_proxy_url;
use super::snapshot::SnapshotAccumulator;

pub(super) async fn collect_model_supply(
    routes: &NativeRoutes,
    owner: i64,
    principal: Option<&AuthContext>,
    routing_res: Result<(i64, Map<String, Value>), RouteStorageError>,
    global_charter: &ResourceCharter,
    health_ledger: &SupplyHealthLedger,
    now_ms: i64,
    acc: &mut SnapshotAccumulator,
) {
    let sources = &mut acc.sources;
    let items = &mut acc.items;
    let supply_units = &mut acc.supply_units;
    let highlights = &mut acc.highlights;
    let mut aggregate_rev = acc.aggregate_rev;
    // 6. Model Providers & OAuth Subscriptions (including Gemini / Antigravity / Claude / Codex)
    match routing_res {
        Ok((rev, doc)) => {
            sources.insert("subscriptions".into(), "ok".into());
            aggregate_rev = aggregate_rev.saturating_add(rev);

            let mut oauth_tokens = Map::new();
            if let Some(auth_ctx) = principal {
                if let Some(status) =
                    oauth_ext::owned_host_codex_status(routes, owner, auth_ctx).await
                {
                    oauth_tokens.insert("codex".to_owned(), json!({"expire": status["expire"]}));
                }
            }
            let routing_val = json!({"document": doc});
            let personal_cli = principal
                .is_some_and(|ctx| oauth::supports_antigravity(routes, ctx))
                && tofu_oauth::antigravity::verified_account(&routing_val).is_some();
            let directory = tofu_oauth::accounts::project_directory(
                &routing_val["document"],
                rev,
                oauth_accounts::all_specs(),
                &oauth_tokens,
                0,
                personal_cli,
                now_seconds(),
            );
            if let Some(subs) = directory.get("subscriptions").and_then(Value::as_array) {
                for sub in subs {
                    let connected = sub
                        .get("connected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let account_count = sub
                        .get("account_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if !connected && account_count == 0 {
                        continue;
                    }
                    highlights.subscriptions += 1;
                    let pid = sub
                        .get("provider")
                        .or_else(|| sub.get("provider_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("sub");
                    let name = sub.get("name").and_then(Value::as_str).unwrap_or(pid);
                    let brand = sub.get("brand").and_then(Value::as_str).unwrap_or(pid);
                    let live_quota = routes.oauth_live_quota.get(owner, pid, "");
                    let mut quota_used_pct: Option<f64> = None;
                    let mut quota_resets_at_ms: Option<i64> = None;
                    let mut metrics = vec![HubMetric::text(
                        "Accounts",
                        account_count.max(u64::from(connected)).to_string(),
                    )];
                    if let Some(ref cached) = live_quota {
                        if let Some(primary) = cached.status_quota.get("primary") {
                            if let Some(used) = primary
                                .get("used_percent")
                                .and_then(Value::as_f64)
                                .filter(|v| v.is_finite())
                            {
                                quota_used_pct = Some(used);
                                let remain = (100.0 - used).clamp(0.0, 100.0);
                                metrics.push(HubMetric::text(
                                    "Quota Remaining",
                                    format!("{:.0}%", remain),
                                ));
                            }
                            if let Some(reset_secs) = primary
                                .get("reset_at")
                                .or_else(|| primary.get("resets_at"))
                                .and_then(Value::as_i64)
                                .filter(|&ts| ts > 0)
                            {
                                quota_resets_at_ms = Some(if reset_secs > 1_000_000_000_000 {
                                    reset_secs
                                } else {
                                    reset_secs.saturating_mul(1000)
                                });
                            }
                        }
                    }
                    items.push(HubResourceItem {
                        id: format!("sub:{pid}"),
                        category: HubCategory::Subscriptions,
                        subtype: "oauth_subscription".into(),
                        name: name.to_owned(),
                        provider: Some(brand.to_owned()),
                        status: if connected {
                            HubHealthStatus::Online
                        } else {
                            HubHealthStatus::Attention
                        },
                        summary: format!(
                            "{} · {} account(s)",
                            if connected {
                                "Connected"
                            } else {
                                "Needs re-auth"
                            },
                            account_count.max(u64::from(connected))
                        ),
                        location: None,
                        endpoint: None,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: Some(name.to_owned()),
                        metrics,
                        tags: vec!["subscription".into(), brand.to_ascii_lowercase()],
                        notes: None,
                        source: HubSourceKind::OAuth,
                        managed: false,
                        enabled: true,
                        has_secret: true,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_settings_tab".into(),
                            target: Some("subscriptions".into()),
                        }),
                        supply_tier: Some(SupplyTier::Subscription),
                        free_quota: None,
                        meta: Some(json!({
                            "provider_id": pid,
                            "used_percent": quota_used_pct,
                            "resets_at_ms": quota_resets_at_ms,
                        })),
                    });
                    supply_units.push(SupplyUnit {
                        id: format!("sub:{pid}"),
                        label: name.to_owned(),
                        provider: name.to_owned(),
                        tier: SupplyTier::Subscription,
                        runtime: Some("tofu_native".into()),
                        model_id: None,
                        family: Some(brand.to_ascii_lowercase()),
                        local_only: false,
                        enabled: connected,
                        resets_at_ms: quota_resets_at_ms,
                        expires_at_ms: None,
                        used_percent: quota_used_pct,
                        unit_cost_usd_per_mtok: None,
                    });
                }
            }

            // 6b. OpenCode Free CLI Pool (zero-cost coding & general models with auto-failover)
            {
                let data_dir = routes.data_dir();
                let (opencode_cli_res, opencode_free_models) = tokio::join!(
                    crate::spawn_blocking(|| tofu_oauth::opencode::find_cli().is_some()),
                    read_opencode_free_catalog(&data_dir, owner),
                );
                let opencode_cli_installed = opencode_cli_res.unwrap_or(false);
                let mut healthy_free = 0usize;
                let mut cooled_free = 0usize;
                for mid in &opencode_free_models {
                    let sid = format!("opencode:{mid}");
                    if health_ledger.is_admissible(&sid, now_ms) {
                        healthy_free += 1;
                    } else {
                        cooled_free += 1;
                    }
                    supply_units.push(SupplyUnit {
                        id: sid,
                        label: format!("OpenCode Free · {mid}"),
                        provider: "OpenCode Free".into(),
                        tier: SupplyTier::Free,
                        runtime: Some("opencode_acp".into()),
                        model_id: Some(mid.clone()),
                        family: Some("opencode".into()),
                        local_only: false,
                        enabled: opencode_cli_installed,
                        resets_at_ms: None,
                        expires_at_ms: None,
                        used_percent: None,
                        unit_cost_usd_per_mtok: Some(0.0),
                    });
                }
                highlights.free_models += opencode_free_models.len();
                let status = if opencode_cli_installed && healthy_free > 0 {
                    HubHealthStatus::Online
                } else if opencode_cli_installed && cooled_free > 0 {
                    HubHealthStatus::Degraded
                } else if opencode_cli_installed {
                    HubHealthStatus::Ready
                } else {
                    HubHealthStatus::Unconfigured
                };
                let summary = if opencode_cli_installed && !opencode_free_models.is_empty() {
                    if cooled_free > 0 {
                        format!(
                            "{healthy_free}/{} free model(s) ready · {cooled_free} cooling (auto-failover active)",
                            opencode_free_models.len()
                        )
                    } else {
                        format!(
                            "{healthy_free} free model(s) ready · Leads auto-route bulk/coding workers here with native failover"
                        )
                    }
                } else if opencode_cli_installed {
                    "CLI installed · Open Subscription Login → OpenCode to probe free model catalog"
                        .into()
                } else {
                    "Install OpenCode CLI in Settings → Subscriptions to unlock zero-cost worker quotas".into()
                };
                items.push(HubResourceItem {
                    id: "sub:opencode_free".into(),
                    category: HubCategory::Subscriptions,
                    subtype: "free_cli_pool".into(),
                    name: "OpenCode Free Pool".into(),
                    provider: Some("OpenCode CLI".into()),
                    status,
                    summary,
                    location: Some("Local CLI".into()),
                    endpoint: None,
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: Some("Free Quota".into()),
                    metrics: vec![
                        HubMetric::text("Free Models", opencode_free_models.len().to_string())
                            .with_tone(if healthy_free > 0 { "success" } else { "muted" }),
                        HubMetric::text(
                            "Failover",
                            if global_charter.auto_fallback_on_free_failure {
                                "Auto → Native"
                            } else {
                                "Manual"
                            },
                        ),
                    ],
                    tags: vec![
                        "free".into(),
                        "opencode".into(),
                        "cli".into(),
                        "auto-failover".into(),
                    ],
                    notes: None,
                    source: HubSourceKind::OAuth,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("subscriptions".into()),
                    }),
                    supply_tier: Some(SupplyTier::Free),
                    free_quota: Some(true),
                    meta: Some(json!({
                        "cli_installed": opencode_cli_installed,
                        "free_models": opencode_free_models,
                        "healthy_count": healthy_free,
                        "cooled_count": cooled_free,
                    })),
                });
            }

            let plan_ids = known_plan_subscription_ids();
            let mut free_offerings_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut total_offerings_by_provider: BTreeMap<String, usize> = BTreeMap::new();
            if let Some(offerings) = routing_val["document"]
                .get("offerings")
                .and_then(Value::as_array)
            {
                for off in offerings {
                    if off.get("enabled").and_then(Value::as_bool) == Some(false) {
                        continue;
                    }
                    let pid = off.get("provider_id").and_then(Value::as_str).unwrap_or("");
                    let mid = off
                        .get("model")
                        .and_then(|m| m.get("model_id").and_then(Value::as_str))
                        .or_else(|| off.get("wire_model_id").and_then(Value::as_str))
                        .unwrap_or("");
                    if pid.is_empty() || mid.is_empty() {
                        continue;
                    }
                    *total_offerings_by_provider
                        .entry(pid.to_owned())
                        .or_insert(0) += 1;
                    let inp = off
                        .get("pricing")
                        .and_then(|p| p.get("input_per_million").and_then(Value::as_f64));
                    let out = off
                        .get("pricing")
                        .and_then(|p| p.get("output_per_million").and_then(Value::as_f64));
                    if is_zero_cost_offering(pid, mid, inp, out) {
                        free_offerings_by_provider
                            .entry(pid.to_owned())
                            .or_default()
                            .push(mid.to_owned());
                    }
                }
            }
            let mut base_url_by_provider: BTreeMap<String, String> = BTreeMap::new();
            if let Some(connections) = routing_val["document"]
                .get("connections")
                .and_then(Value::as_array)
            {
                for conn in connections {
                    if conn.get("enabled").and_then(Value::as_bool) == Some(false) {
                        continue;
                    }
                    let pid = conn
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let url = conn
                        .get("base_url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if !pid.is_empty() {
                        if let Some(u) = url {
                            base_url_by_provider
                                .entry(pid.to_owned())
                                .or_insert_with(|| sanitize_proxy_url(u));
                        }
                    }
                }
            }

            // Support BOTH canonical v2 array (`providers: [{"provider_id": ...}]`)
            // and legacy object map (`providers: {"pid": {...}}`).
            let mut provider_entries: Vec<(String, &Map<String, Value>)> = Vec::new();
            match routing_val["document"].get("providers") {
                Some(Value::Array(arr)) => {
                    for item in arr {
                        if let Some(pobj) = item.as_object() {
                            let pid = pobj
                                .get("provider_id")
                                .or_else(|| pobj.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            if !pid.is_empty() {
                                provider_entries.push((pid.to_owned(), pobj));
                            }
                        }
                    }
                }
                Some(Value::Object(map)) => {
                    for (pid, pval) in map {
                        if let Some(pobj) = pval.as_object() {
                            provider_entries.push((pid.clone(), pobj));
                        }
                    }
                }
                _ => {}
            }

            for (pid_owned, pobj) in provider_entries {
                let pid = &pid_owned;
                let enabled = pobj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if !enabled {
                    continue;
                }
                highlights.model_providers += 1;
                let name = pobj
                    .get("name")
                    .or_else(|| pobj.get("display_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(pid);
                let base_url = pobj
                    .get("base_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(sanitize_proxy_url)
                    .or_else(|| base_url_by_provider.get(pid).cloned());
                let model_count = pobj
                    .get("models")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or_else(|| total_offerings_by_provider.get(pid).copied().unwrap_or(0));
                let (role, linked_sub) = classify_provider(pid, &plan_ids);
                let local = is_local_hosted_provider(pid, base_url.as_deref());
                let free_models = free_offerings_by_provider.get(pid);
                let free_model_count = free_models.map(Vec::len).unwrap_or(0);
                highlights.free_models += free_model_count;
                let supply_tier = if local {
                    highlights.local_models += 1;
                    SupplyTier::LocalHosted
                } else {
                    match role {
                        ProviderRole::SubscriptionPrimary => SupplyTier::Subscription,
                        ProviderRole::SubscriptionApiCredit => {
                            highlights.companion_credits += 1;
                            SupplyTier::CompanionCredit
                        }
                        ProviderRole::Standalone
                            if free_model_count > 0 && free_model_count == model_count =>
                        {
                            SupplyTier::Free
                        }
                        ProviderRole::Standalone => SupplyTier::PaidByo,
                    }
                };
                supply_units.push(SupplyUnit {
                    id: format!("provider:{pid}"),
                    label: name.to_owned(),
                    provider: name.to_owned(),
                    tier: supply_tier,
                    runtime: Some("tofu_native".into()),
                    model_id: None,
                    family: linked_sub.clone().or_else(|| Some(pid.clone())),
                    local_only: local,
                    enabled: true,
                    resets_at_ms: None,
                    expires_at_ms: None,
                    used_percent: None,
                    unit_cost_usd_per_mtok: if local || supply_tier == SupplyTier::Free {
                        Some(0.0)
                    } else {
                        None
                    },
                });
                if let Some(fmodels) = free_models {
                    for mid in fmodels.iter().take(12) {
                        supply_units.push(SupplyUnit {
                            id: format!("free_api:{pid}:{mid}"),
                            label: format!("{name} (Free) · {mid}"),
                            provider: format!("{name} (:free)"),
                            tier: SupplyTier::Free,
                            runtime: Some("tofu_native".into()),
                            model_id: Some(mid.clone()),
                            family: Some(pid.clone()),
                            local_only: false,
                            enabled: true,
                            resets_at_ms: None,
                            expires_at_ms: None,
                            used_percent: None,
                            unit_cost_usd_per_mtok: Some(0.0),
                        });
                    }
                }
                let mut metrics = Vec::new();
                if model_count > 0 {
                    metrics.push(HubMetric::text("Models", model_count.to_string()));
                }
                if free_model_count > 0 {
                    metrics.push(
                        HubMetric::text("Free", format!("{free_model_count} free"))
                            .with_tone("success"),
                    );
                }
                if supply_tier == SupplyTier::CompanionCredit {
                    metrics.push(HubMetric::text("Tier", "API Credit 赠金").with_tone("success"));
                } else if local {
                    metrics.push(HubMetric::text("Tier", "Local Free").with_tone("success"));
                }
                let mut tags = vec!["provider".into(), "llm".into()];
                if supply_tier == SupplyTier::CompanionCredit {
                    tags.push("credit".into());
                }
                if free_model_count > 0 || local {
                    tags.push("free".into());
                }
                items.push(HubResourceItem {
                    id: format!("provider:{pid}"),
                    category: HubCategory::Subscriptions,
                    subtype: if supply_tier == SupplyTier::CompanionCredit {
                        "companion_credit".into()
                    } else if local {
                        "local_llm_serve".into()
                    } else {
                        "model_provider".into()
                    },
                    name: name.to_owned(),
                    provider: Some(match supply_tier {
                        SupplyTier::CompanionCredit => "Companion API Credit".into(),
                        SupplyTier::LocalHosted => "Local GPU LLM".into(),
                        SupplyTier::Free => "Free Model API".into(),
                        _ => "Model API".into(),
                    }),
                    status: HubHealthStatus::Online,
                    summary: if free_model_count > 0 {
                        format!("{model_count} model(s) · {free_model_count} zero-cost free tier")
                    } else if model_count > 0 {
                        format!("{model_count} model(s) configured")
                    } else {
                        "Configured LLM provider".into()
                    },
                    location: local.then(|| "Local / LAN".into()),
                    endpoint: base_url,
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: linked_sub,
                    metrics,
                    tags,
                    notes: None,
                    source: HubSourceKind::Providers,
                    managed: false,
                    enabled: true,
                    has_secret: !local,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some(if supply_tier == SupplyTier::CompanionCredit {
                            "subscriptions".into()
                        } else {
                            "api".into()
                        }),
                    }),
                    supply_tier: Some(supply_tier),
                    free_quota: (free_model_count > 0 || local).then_some(true),
                    meta: Some(json!({ "provider_id": pid, "free_model_count": free_model_count })),
                });
            }
        }
        Err(_) => {
            sources.insert("subscriptions".into(), "degraded".into());
        }
    }

    acc.aggregate_rev = aggregate_rev;
}

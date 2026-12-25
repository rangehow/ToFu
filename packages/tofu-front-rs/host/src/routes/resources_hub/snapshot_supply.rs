use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, oauth, oauth_accounts, oauth_ext, NativeRoutes, RouteStorageError,
};
use serde_json::{json, Map, Value};
use tofu_model_routing::subscriptions::{
    classify_provider, known_plan_subscription_ids, ProviderRole,
};
use tofu_resource_fabric::hub::{
    HubActionHint, HubCategory, HubHealthStatus, HubMetric, HubResourceItem, HubSourceKind,
};
use tofu_resource_fabric::supply::{
    project_routing_provider_supply, ResourceCharter, RoutingProviderKind, SupplyHealthLedger,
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
                        credential_id: None,
                        credential_name: None,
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
                let opencode_has_free_models = !opencode_free_models.is_empty();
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
                    tags: {
                        let mut tags =
                            vec!["opencode".into(), "cli".into(), "auto-failover".into()];
                        if opencode_has_free_models {
                            tags.insert(0, "free".into());
                        }
                        tags
                    },
                    notes: None,
                    source: HubSourceKind::OAuth,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    credential_id: None,
                    credential_name: None,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("subscriptions".into()),
                    }),
                    supply_tier: Some(if opencode_has_free_models {
                        SupplyTier::Free
                    } else {
                        SupplyTier::Subscription
                    }),
                    free_quota: opencode_has_free_models.then_some(true),
                    meta: Some(json!({
                        "cli_installed": opencode_cli_installed,
                        "free_models": opencode_free_models,
                        "healthy_count": healthy_free,
                        "cooled_count": cooled_free,
                    })),
                });
            }

            // 6c. Other installed External Coding CLIs (Antigravity, Codex, Claude Code,
            //     Command Code, Qwen Code, Kiro, Copilot, Gemini CLI) discovered via
            //     the unified `tofu_agent_runtime::registry`.
            {
                let data_dir = routes.data_dir();
                let (installed_clis_res, ag_cached_models) = tokio::join!(
                    crate::spawn_blocking(tofu_agent_runtime::registry::discover_installed_clis),
                    oauth::read_cached_antigravity_models(&data_dir),
                );
                let installed_clis = installed_clis_res.unwrap_or_default();
                let ag_model_ids: Vec<String> = ag_cached_models
                    .iter()
                    .filter_map(|row| row.get("id").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                for cli in installed_clis {
                    if cli.driver == "opencode_acp" {
                        continue;
                    }
                    if cli.driver == "acp" {
                        if personal_cli && !ag_model_ids.is_empty() {
                            for mid in &ag_model_ids {
                                supply_units.push(SupplyUnit {
                                    id: format!("antigravity:{mid}"),
                                    label: format!("Antigravity CLI · {mid}"),
                                    provider: "Antigravity (CLI)".into(),
                                    // Antigravity is an independent authorized
                                    // non-free CLI path; installation, health,
                                    // or personal quota never makes it free.
                                    tier: SupplyTier::Subscription,
                                    runtime: Some("acp".into()),
                                    model_id: Some(mid.clone()),
                                    family: Some("google".into()),
                                    local_only: false,
                                    enabled: true,
                                    resets_at_ms: None,
                                    expires_at_ms: None,
                                    used_percent: None,
                                    unit_cost_usd_per_mtok: None,
                                });
                            }
                        }
                        continue;
                    }
                    let tier = SupplyTier::Subscription;
                    supply_units.push(SupplyUnit {
                        id: format!("cli:{}", cli.driver),
                        label: cli.display_name.clone(),
                        provider: cli.display_name.clone(),
                        tier,
                        runtime: Some(cli.driver.clone()),
                        model_id: None,
                        family: Some(cli.subscription.clone()),
                        local_only: false,
                        enabled: true,
                        resets_at_ms: None,
                        expires_at_ms: None,
                        used_percent: None,
                        unit_cost_usd_per_mtok: None,
                    });
                    items.push(HubResourceItem {
                        id: format!("cli:{}", cli.driver),
                        category: HubCategory::Subscriptions,
                        subtype: "external_cli".into(),
                        name: cli.display_name.clone(),
                        provider: Some(cli.protocol.as_str().to_owned()),
                        status: HubHealthStatus::Online,
                        summary: format!(
                            "Installed (`{}`) · Usable via runtime=\"{}\" in Workers & Swarms with auto-failover",
                            cli.executable_name, cli.driver
                        ),
                        location: Some("Local CLI".into()),
                        endpoint: None,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: Some(cli.subscription.clone()),
                        metrics: vec![
                            HubMetric::text("Protocol", cli.protocol.as_str().to_owned()),
                            HubMetric::text("Driver", cli.driver.clone()).with_tone("success"),
                        ],
                        tags: vec![
                            "cli".into(),
                            cli.subscription.clone(),
                            cli.protocol.as_str().to_owned(),
                            "auto-failover".into(),
                        ],
                        notes: None,
                        source: HubSourceKind::OAuth,
                        managed: false,
                        enabled: true,
                        has_secret: false,
                        credential_id: None,
                        credential_name: None,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_settings_tab".into(),
                            target: Some("subscriptions".into()),
                        }),
                        supply_tier: Some(tier),
                        free_quota: None,
                        meta: Some(json!({
                            "driver": cli.driver,
                            "subscription": cli.subscription,
                            "protocol": cli.protocol.as_str(),
                            "executable": cli.executable_name,
                        })),
                    });
                }
            }

            append_provider_supply_from_doc(&routing_val["document"], acc);
        }
        Err(_) => {
            sources.insert("subscriptions".into(), "degraded".into());
        }
    }

    acc.aggregate_rev = aggregate_rev;
}

pub(super) fn append_provider_supply_from_doc(doc: &Value, acc: &mut SnapshotAccumulator) {
    let items = &mut acc.items;
    let supply_units = &mut acc.supply_units;
    let highlights = &mut acc.highlights;
    let known_credentials = acc.known_credentials.get_or_insert_default();
    let plan_ids = known_plan_subscription_ids();
    let projected = project_routing_provider_supply(doc, |pid_lower| {
        let (role, linked_sub) = classify_provider(pid_lower, &plan_ids);
        let kind = match role {
            ProviderRole::SubscriptionPrimary => RoutingProviderKind::SubscriptionPrimary,
            ProviderRole::SubscriptionApiCredit => RoutingProviderKind::SubscriptionApiCredit,
            ProviderRole::Standalone => RoutingProviderKind::Standalone,
        };
        (kind, linked_sub)
    });

    for provider in projected {
        let pid = &provider.provider_id;
        let name = &provider.label;
        highlights.model_providers += 1;
        let base_url = provider
            .base_url
            .as_deref()
            .map(sanitize_proxy_url)
            .filter(|s| !s.is_empty());
        let model_count = provider.total_model_count;
        let local = provider.is_local_hosted;
        let runtime = provider.runtime;
        let free_model_count = provider.free_models.len();
        highlights.free_models += free_model_count;
        let supply_tier = if local {
            highlights.local_models += 1;
            SupplyTier::LocalHosted
        } else {
            match provider.kind {
                RoutingProviderKind::SubscriptionPrimary => SupplyTier::Subscription,
                RoutingProviderKind::SubscriptionApiCredit => {
                    highlights.companion_credits += 1;
                    SupplyTier::CompanionCredit
                }
                RoutingProviderKind::Standalone
                    if free_model_count > 0 && free_model_count == model_count =>
                {
                    SupplyTier::Free
                }
                RoutingProviderKind::Standalone => SupplyTier::PaidByo,
            }
        };
        let linked_sub = provider.linked_subscription;
        supply_units.push(SupplyUnit {
            id: format!("provider:{pid}"),
            label: name.clone(),
            provider: name.clone(),
            tier: supply_tier,
            runtime: Some(runtime.into()),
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
        for mid in &provider.free_models {
            supply_units.push(SupplyUnit {
                id: format!("free_api:{pid}:{mid}"),
                label: format!("{name} (Free) · {mid}"),
                provider: format!("{name} (:free)"),
                tier: SupplyTier::Free,
                runtime: Some(runtime.into()),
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
        let mut metrics = Vec::new();
        if model_count > 0 {
            metrics.push(HubMetric::text("Models", model_count.to_string()));
        }
        if free_model_count > 0 {
            metrics.push(
                HubMetric::text("Free", format!("{free_model_count} free")).with_tone("success"),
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
            credential_id: None,
            credential_name: None,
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
        if !provider.credential_health_keys.is_empty() {
            known_credentials.insert(provider.provider_id, provider.credential_health_keys);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_resource_fabric::supply::build_waterfall;

    #[test]
    fn append_provider_supply_resolves_v2_accesses_excludes_stale_drops_12_cap_and_tags_local_cli()
    {
        let mut offerings = vec![
            json!({
                "offering_id": "off-ag-free",
                "provider_access_id": "pa-ag",
                "enabled": true,
                "model": {"model_id": "gemini-2.5-flash:free"},
            }),
            json!({
                "offering_id": "off-oc-free",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "service_tier": "free",
                "free_tier": true,
                "model": {"model_id": "muse-ember-1.1"},
            }),
            json!({
                "offering_id": "off-oc-unmarked",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "model": {"model_id": "opencode/paid-free-name"},
            }),
            json!({
                "offering_id": "off-or-paid",
                "provider_access_id": "pa-or",
                "enabled": true,
                "model": {"model_id": "claude-sonnet"},
            }),
            json!({
                "offering_id": "off-or-disabled",
                "provider_access_id": "pa-or",
                "enabled": false,
                "model": {"model_id": "disabled-model:free"},
            }),
            json!({
                "offering_id": "off-or-stale",
                "provider_access_id": "pa-or",
                "enabled": true,
                "stale": true,
                "model": {"model_id": "stale-model:free"},
            }),
            json!({
                "offering_id": "off-or-disabled-access",
                "provider_access_id": "pa-or-disabled",
                "enabled": true,
                "model": {"model_id": "blocked-access:free"},
            }),
            json!({
                "offering_id": "off-vllm",
                "provider_access_id": "pa-vllm",
                "enabled": true,
                "model": {"model_id": "qwen-32b"},
            }),
        ];
        for i in 1..=15 {
            offerings.push(json!({
                "offering_id": format!("off-or-{i:02}"),
                "provider_access_id": "pa-or",
                "enabled": true,
                "model": {"model_id": format!("open-model-{i:02}:free")},
            }));
        }

        let doc = json!({
            "providers": [
                {"provider_id": "local_cli:antigravity", "name": "Antigravity CLI", "enabled": true},
                {"provider_id": "LOCAL_CLI:Opencode", "name": "OpenCode CLI Upper", "enabled": true},
                {"provider_id": "custom_vllm", "name": "Local vLLM", "enabled": true},
                {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true},
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-ag", "provider_id": "local_cli:antigravity", "enabled": true},
                {"provider_access_id": "pa-oc", "provider_id": "LOCAL_CLI:Opencode", "enabled": true},
                {"provider_access_id": "pa-vllm", "provider_id": "custom_vllm", "enabled": true},
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
                {"provider_access_id": "pa-or-disabled", "provider_id": "openrouter", "enabled": false},
            ],
            "connections": [
                {"connection_id": "c-ag", "provider_access_id": "pa-ag", "base_url": "http://127.0.0.1:9999", "enabled": true},
                {"connection_id": "c-vllm", "provider_access_id": "pa-vllm", "base_url": "http://127.0.0.1:8000/v1", "enabled": true},
                {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://user:secret@openrouter.ai/api/v1", "enabled": true},
            ],
            "offerings": offerings,
        });

        let mut acc = SnapshotAccumulator::default();
        append_provider_supply_from_doc(&doc, &mut acc);

        let ag_provider = acc
            .supply_units
            .iter()
            .find(|u| u.id == "provider:local_cli:antigravity")
            .expect("antigravity provider unit");
        assert_eq!(ag_provider.runtime.as_deref(), Some("local_cli"));
        assert_eq!(ag_provider.tier, SupplyTier::Subscription);
        assert!(!ag_provider.local_only);

        assert!(
            !acc.supply_units.iter().any(|u| {
                u.tier == SupplyTier::Free
                    && (u.label.contains("Antigravity") || u.id.contains("local_cli:antigravity"))
            }),
            "Antigravity must never be listed as free: {:?}",
            acc.supply_units
        );
        assert!(
            !acc.supply_units
                .iter()
                .any(|u| u.id == "free_api:local_cli:antigravity:gemini-2.5-flash:free"),
            "Antigravity model-name suffix must not create a free unit"
        );

        let oc_upper = acc
            .supply_units
            .iter()
            .find(|u| u.id == "provider:LOCAL_CLI:Opencode")
            .expect("uppercase local_cli unit");
        assert_eq!(oc_upper.runtime.as_deref(), Some("local_cli"));
        assert_eq!(oc_upper.tier, SupplyTier::Subscription);
        let oc_free: Vec<&SupplyUnit> = acc
            .supply_units
            .iter()
            .filter(|u| u.id.starts_with("free_api:LOCAL_CLI:Opencode:"))
            .collect();
        assert_eq!(
            oc_free.len(),
            1,
            "only the explicitly free-marked OpenCode offering is free: {oc_free:?}"
        );
        assert_eq!(oc_free[0].model_id.as_deref(), Some("muse-ember-1.1"));

        let vllm = acc
            .supply_units
            .iter()
            .find(|u| u.id == "provider:custom_vllm")
            .expect("vllm provider unit");
        assert_eq!(vllm.tier, SupplyTier::LocalHosted);
        assert!(vllm.local_only);
        assert_eq!(vllm.runtime.as_deref(), Some("tofu_native"));

        let or_free: Vec<&SupplyUnit> = acc
            .supply_units
            .iter()
            .filter(|u| u.id.starts_with("free_api:openrouter:"))
            .collect();
        assert_eq!(
            or_free.len(),
            15,
            "all 15 enabled non-stale free models must be emitted without truncation"
        );
        assert!(or_free
            .iter()
            .all(|u| u.runtime.as_deref() == Some("tofu_native")));

        let or_item = acc
            .items
            .iter()
            .find(|i| i.id == "provider:openrouter")
            .expect("openrouter hub item");
        assert_eq!(
            or_item.endpoint.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert!(
            or_item
                .metrics
                .iter()
                .any(|m| m.label == "Models" && m.value == "16"),
            "expected 16 total non-stale enabled offerings, got {:?}",
            or_item.metrics
        );
        assert_eq!(
            acc.highlights.free_models, 16,
            "15 OpenRouter :free offerings + 1 free-marked OpenCode model"
        );

        // Exhausting openrouter's credential marks its provider and all 15 free units cooled.
        let now = 1_800_000_000_000i64;
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openrouter", "cred-or", ""),
            "quota exhausted",
            Some(now + 60_000),
            now,
        );
        let wf = build_waterfall(&acc.supply_units, &ledger, now + 1_000);
        let free_tier = wf.iter().find(|t| t.tier == SupplyTier::Free).unwrap();
        assert_eq!(
            (free_tier.total, free_tier.healthy, free_tier.cooled),
            (16, 1, 15)
        );
        assert!(
            free_tier
                .sources
                .iter()
                .all(|source| !source.contains("Antigravity")),
            "Antigravity must not appear as a Free waterfall source: {:?}",
            free_tier.sources
        );
    }
}

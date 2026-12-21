//! Unified External CLI/ACP Runtime Health & Failover Bridge.
//!
//! Shared by BOTH direct/delegated external Turns (`antigravity.rs`) AND Swarm
//! external sub-agents (`swarm_native.rs`) so every external runtime execution
//! (`codex_app_server`, `claude_code`, `opencode_acp`, `acp`) writes to the
//! single [`SupplyHealthAuthority`], filters unhealthy runtimes before spawn,
//! and resolves healthy native fallback models through one code path.

use super::*;
use tofu_model_routing::resilience::{
    classify_supply_signal, FailureVerdict, ObservationSource, RawFailureSignal, RouteIdentity,
    SupplyHealthAuthority,
};
use tofu_resource_fabric::supply::SupplyFailureClass;

/// Map an external runtime driver name to its canonical subscription label
/// using the unified `tofu_agent_runtime::registry` catalog.
pub(super) fn subscription_for_runtime(driver: &str) -> Option<&'static str> {
    tofu_agent_runtime::registry::find_spec_by_driver(driver).map(|spec| spec.subscription)
}

/// Construct the canonical [`RouteIdentity`] for an external CLI/ACP target.
pub(super) fn external_route_identity(
    driver: &str,
    subscription: &str,
    model_id: &str,
) -> RouteIdentity {
    RouteIdentity {
        provider_id: format!("local_cli:{subscription}"),
        logical_model_id: model_id.to_owned(),
        wire_model_id: model_id.to_owned(),
        external_runtime: Some((driver.to_owned(), subscription.to_owned())),
        ..Default::default()
    }
}

/// True when the external runtime target is admissible (Healthy or Half-Open
/// ready) in the unified [`SupplyHealthAuthority`].
pub(super) fn is_external_runtime_admissible(
    authority: &SupplyHealthAuthority,
    tenant_id: &str,
    owner_user_id: u64,
    driver: &str,
    subscription: &str,
    model_id: &str,
    now_ms: u64,
) -> bool {
    let route = external_route_identity(driver, subscription, model_id);
    authority
        .evaluate_route(tenant_id, owner_user_id, &route, 0, now_ms)
        .is_admissible()
}

/// Record a healthy completion for an external runtime target in BOTH the live
/// [`SupplyHealthAuthority`] and (for OpenCode free supply) the durable supply
/// ledger.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_external_runtime_success(
    authority: &SupplyHealthAuthority,
    client: &StorageV2Client,
    tenant_id: &str,
    owner_user_id: u64,
    driver: &str,
    subscription: &str,
    model_id: &str,
    now_ms: u64,
) {
    let route = external_route_identity(driver, subscription, model_id);
    authority.record_scope_success(tenant_id, owner_user_id, &route.deployment_scope(), now_ms);
    if !model_id.trim().is_empty() {
        super::super::tools::resource_brief::record_supply_success(
            client,
            owner_user_id,
            &format!("{subscription}:{model_id}"),
            now_ms as i64,
        );
    }
}

/// Classify and record an external runtime failure in BOTH the live
/// [`SupplyHealthAuthority`] and (for OpenCode free supply) the durable supply
/// ledger, returning both the unified [`FailureVerdict`] and the legacy
/// [`SupplyFailureClass`] for callers that gate automatic failover.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_external_runtime_failure(
    authority: &SupplyHealthAuthority,
    client: &StorageV2Client,
    tenant_id: &str,
    owner_user_id: u64,
    driver: &str,
    subscription: &str,
    model_id: &str,
    error_code: &str,
    detail: &str,
    now_ms: u64,
) -> (FailureVerdict, SupplyFailureClass) {
    let route = external_route_identity(driver, subscription, model_id);
    let verdict = classify_supply_signal(&RawFailureSignal {
        source: ObservationSource::ExternalCli,
        http_status: None,
        headers: &[],
        error_code: Some(error_code),
        body_or_detail: detail,
        route: &route,
        now_ms,
        oauth_refresh_exhausted: false,
    });
    authority.record_verdict(
        tenant_id,
        owner_user_id,
        &verdict,
        ObservationSource::ExternalCli,
        now_ms,
    );
    let failure_class =
        tofu_resource_fabric::supply::classify_supply_failure(error_code, detail, None);
    if !model_id.trim().is_empty() {
        super::super::tools::resource_brief::record_supply_failure(
            client,
            owner_user_id,
            &format!("{subscription}:{model_id}"),
            failure_class,
            detail,
            None,
            now_ms as i64,
        );
    }
    (verdict, failure_class)
}

/// Dynamically resolve the healthiest authorized native fallback model from the
/// owner's `tofu.model-routing/v2` authority when an external runtime fails and
/// no static `nativeFallbackModel` was supplied.
pub(super) fn resolve_dynamic_native_fallback(
    ctx: &ServeContext,
    config: &Map<String, Value>,
    exclude_model: &str,
) -> Option<String> {
    if ctx.owner_user_id == 0 {
        return None;
    }
    let tenant = config
        .get("tenantId")
        .or_else(|| config.get("tenant_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let q = json!({
        "owner_user_id": ctx.owner_user_id,
        "tenant_id": tenant,
    });
    let doc = ctx
        .client
        .query("model_routing.get", q.as_object(), None, None)
        .ok()
        .and_then(|row| row.get("document").cloned())?;
    let config_dir = if ctx.data_root.join("config").is_dir() {
        ctx.data_root.join("config")
    } else {
        ctx.data_root.clone()
    };
    let resolver = super::super::provider_routing::StorageProviderResolver::for_storage_client(
        Arc::clone(&ctx.client),
        config_dir,
    )
    .with_oauth_manager(Arc::clone(&ctx.oauth_manager));
    let fallbacks = super::super::supply_broker::resolve_healthy_fallback_models(
        &resolver,
        &doc,
        ctx.owner_user_id,
        tenant,
        exclude_model,
        "",
        config.get("fallbackModel").and_then(Value::as_str),
        false,
        vec!["text".to_owned()],
        4096,
        &ctx.circuit_breaker,
    );
    fallbacks.into_iter().next().map(|m| m.model_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_model_routing::resilience::FailureClass;

    #[test]
    fn external_runtime_bridge_tracks_health_and_self_heals() {
        assert_eq!(subscription_for_runtime("codex_app_server"), Some("codex"));
        assert_eq!(subscription_for_runtime("claude_code"), Some("claude"));
        assert_eq!(subscription_for_runtime("opencode_acp"), Some("opencode"));
        let authority = SupplyHealthAuthority::new();
        let now = 1_700_000_000_000u64;
        assert!(is_external_runtime_admissible(
            &authority,
            "",
            7,
            "codex_app_server",
            "codex",
            "gpt-5.4",
            now,
        ));
        let route = external_route_identity("codex_app_server", "codex", "gpt-5.4");
        let verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::ExternalCli,
            http_status: Some(429),
            headers: &[],
            error_code: Some("rate_limit_exceeded"),
            body_or_detail: "429 usage limit reached; try again later",
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert!(matches!(
            verdict.class,
            FailureClass::RateLimitBurst | FailureClass::QuotaExhausted
        ));
        authority.record_verdict("", 7, &verdict, ObservationSource::ExternalCli, now);
        assert!(!is_external_runtime_admissible(
            &authority,
            "",
            7,
            "codex_app_server",
            "codex",
            "gpt-5.4",
            now + 500,
        ));
        authority.record_scope_success("", 7, &route.deployment_scope(), now + 1000);
        assert!(is_external_runtime_admissible(
            &authority,
            "",
            7,
            "codex_app_server",
            "codex",
            "gpt-5.4",
            now + 1001,
        ));
    }
}

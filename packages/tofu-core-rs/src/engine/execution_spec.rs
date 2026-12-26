#![forbid(unsafe_code)]
//! Single authoritative normalizer and sanitizer for Turn/Worker `attempt["config"]`.
//!
//! Contract: `contracts/execution_spec_v1.schema.json`
//! Generated DTOs: `tofu_contracts::generated_execution_spec`.
//!
//! Centralizes camelCase/snake_case alias extraction (`creatorId`/`creator_id`,
//! `preferredProviderId`/`providerId`/`provider_id`/`routing.preferred_provider_id`,
//! `offeringId`/`offering_id`, `deploymentId`/`deployment_id`, `maxTokens`/`max_tokens`,
//! `planMode`/`plan_mode`, `sessionRole`/`session_role`, `dagNodeId`/`dag_node_id`,
//! `modelRef`, `externalRuntime`, `_delegatedWorkerScope`, `_supplyResumeAfterMs`, ...)
//! so bootstrap, role policy, failover, and successor creation never drift.

use serde_json::{json, Map, Value};
use tofu_contracts::generated_execution_spec::{
    ContinuitySpec, ExecutionRoleKind, ExecutionSpec, RouteSelectionSpec, RuntimeBindingSpec,
    FAILOVER_PROVIDER_KEYS, FAILOVER_STRIPPED_PIN_KEYS, SUCCESSOR_STRIPPED_KEYS,
};

use super::provider_routing::RouteLookup;
use super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY;
use super::tools::tool_role_policy::SessionRole;

fn non_empty_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = map.get(*key).and_then(Value::as_str).map(str::trim) {
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn non_empty_str_owned(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    non_empty_str(map, keys).map(str::to_owned)
}

fn bool_any(map: &Map<String, Value>, keys: &[&str], default: bool) -> bool {
    for key in keys {
        if let Some(v) = map.get(*key).and_then(Value::as_bool) {
            return v;
        }
    }
    default
}

/// Parse an unstructured `attempt["config"]` JSON object into the canonical
/// [`ExecutionSpec`] contract DTO once, normalizing all legacy camelCase and
/// snake_case aliases.
pub fn parse_execution_spec(
    config: &Map<String, Value>,
    fallback_model: &str,
    data_root: Option<&std::path::Path>,
    owner_user_id: u64,
) -> ExecutionSpec {
    let model_ref = config.get("modelRef").and_then(Value::as_object);
    let model_id = non_empty_str(config, &["model", "modelId", "model_id"])
        .or_else(|| model_ref.and_then(|r| non_empty_str(r, &["model_id", "modelId"])))
        .unwrap_or(fallback_model)
        .to_owned();
    let tenant_id = non_empty_str(config, &["tenantId", "tenant_id"])
        .unwrap_or_default()
        .to_owned();
    let creator_id = non_empty_str_owned(config, &["creatorId", "creator_id"])
        .or_else(|| model_ref.and_then(|r| non_empty_str_owned(r, &["creator_id", "creatorId"])));
    let preferred_provider_id = non_empty_str_owned(
        config,
        &["preferredProviderId", "providerId", "provider_id"],
    )
    .or_else(|| {
        config
            .get("routing")
            .and_then(Value::as_object)
            .and_then(|r| non_empty_str_owned(r, &["preferred_provider_id"]))
    })
    .or_else(|| model_ref.and_then(|r| non_empty_str_owned(r, &["provider_id", "providerId"])));
    let offering_id = non_empty_str_owned(config, &["offeringId", "offering_id"])
        .or_else(|| model_ref.and_then(|r| non_empty_str_owned(r, &["offering_id", "offeringId"])));
    let deployment_id = non_empty_str_owned(config, &["deploymentId", "deployment_id"]);
    let max_tokens = config
        .get("maxTokens")
        .or_else(|| config.get("max_tokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let temperature = config.get("temperature").and_then(Value::as_f64);
    let disable_model_fallback = bool_any(
        config,
        &["disableModelFallback", "disable_model_fallback"],
        false,
    );

    let route = RouteSelectionSpec {
        model_id,
        tenant_id,
        creator_id,
        preferred_provider_id,
        offering_id,
        deployment_id,
        disable_model_fallback,
        max_tokens,
        temperature,
    };

    let runtime = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|raw| {
            let driver = raw.get("runtime").and_then(Value::as_str)?.trim();
            if driver.is_empty() {
                return None;
            }
            let subscription = raw
                .get("subscription")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(match driver {
                    "codex_app_server" => "codex",
                    "claude_code" => "claude",
                    "opencode_acp" => "opencode",
                    _ => "antigravity",
                });
            Some(RuntimeBindingSpec {
                driver: driver.to_owned(),
                subscription: subscription.to_owned(),
                account_id: non_empty_str_owned(
                    config,
                    &[tofu_oauth::antigravity::ATTEMPT_ACCOUNT],
                ),
                native_fallback_model: non_empty_str_owned(
                    config,
                    &["nativeFallbackModel", "native_fallback_model"],
                ),
                auto_fallback_on_free_failure: bool_any(
                    config,
                    &["autoFallbackOnFreeFailure", "auto_fallback_on_free_failure"],
                    true,
                ),
            })
        });

    let goal_run_id = config.get("goalRunId").and_then(|v| {
        if v.is_null() {
            None
        } else if let Some(s) = v.as_str() {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        } else {
            Some(v.to_string())
        }
    });
    let continuity = ContinuitySpec {
        is_delegated_worker: config
            .get(DELEGATED_WORKER_SCOPE_KEY)
            .is_some_and(Value::is_object),
        goal_run_id,
        autopilot: bool_any(config, &["autopilot"], false),
        is_automation: config
            .get(tofu_contracts::automation_agent::ATTEMPT_FIELD)
            .is_some_and(Value::is_object),
        dag_node_id: non_empty_str_owned(config, &["dagNodeId", "dag_node_id"]),
        dag_coordinator_wake: bool_any(config, &["dagCoordinatorWake"], false),
        supply_resume_after_ms: config.get("_supplyResumeAfterMs").and_then(Value::as_u64),
        supply_resume_routing_revision: config
            .get("_supplyResumeRoutingRevision")
            .and_then(Value::as_u64),
        supply_resume_source_attempt_id: non_empty_str_owned(
            config,
            &["_supplyResumeSourceAttemptId"],
        ),
    };

    let role = session_role_to_kind(SessionRole::resolve_from_config(
        config,
        data_root,
        owner_user_id,
    ));

    ExecutionSpec {
        route,
        runtime,
        role,
        continuity,
        plan_mode: bool_any(config, &["planMode", "plan_mode"], false),
        headless_checkpoint: config.contains_key("headlessCheckpoint"),
    }
}

pub const fn session_role_to_kind(role: SessionRole) -> ExecutionRoleKind {
    match role {
        SessionRole::GlobalRouterL0 => ExecutionRoleKind::GlobalRouterL0,
        SessionRole::AttendedCoordinator => ExecutionRoleKind::AttendedProjectCoordinator,
        SessionRole::ProjectCoordinatorL1 => ExecutionRoleKind::ProjectCoordinatorL1,
        SessionRole::Watchdog => ExecutionRoleKind::Watchdog,
        SessionRole::TaskWorkerL2 => ExecutionRoleKind::TaskWorkerL2,
        SessionRole::Unspecified => ExecutionRoleKind::Unspecified,
    }
}

/// Build a canonical [`RouteLookup`] from normalized `attempt["config"]` route pins.
pub fn build_route_lookup(
    owner_user_id: u64,
    attempt_config: &Map<String, Value>,
    model: &str,
) -> RouteLookup {
    let spec = parse_execution_spec(attempt_config, model, None, owner_user_id);
    let mut lookup = RouteLookup::for_model(owner_user_id, model);
    lookup.tenant_id = spec.route.tenant_id;
    if let Some(creator_id) = spec.route.creator_id {
        lookup.creator_id = Some(creator_id);
    }
    lookup.preferred_provider_id = spec.route.preferred_provider_id;
    lookup.offering_id = spec.route.offering_id;
    lookup.deployment_id = spec.route.deployment_id;
    lookup
}

/// Strip transient per-attempt execution, recovery, and supply-resume keys
/// defined by [`SUCCESSOR_STRIPPED_KEYS`] when constructing a successor config.
pub fn strip_for_successor(source_config: &Map<String, Value>) -> Value {
    let mut clean = Map::new();
    for (key, value) in source_config {
        if SUCCESSOR_STRIPPED_KEYS.contains(&key.as_str()) {
            continue;
        }
        clean.insert(key.clone(), value.clone());
    }
    Value::Object(clean)
}

/// Sanitize an `attempt["config"]` map when failing over from an external CLI
/// runtime to a native provider route, removing stale runtime/offering/deployment
/// pins defined by [`FAILOVER_STRIPPED_PIN_KEYS`] and [`FAILOVER_PROVIDER_KEYS`].
pub fn apply_native_failover(
    attempt_config: &mut Map<String, Value>,
    native_model: String,
    trail: Vec<Value>,
    worktree_status: &str,
) -> String {
    attempt_config.remove("externalRuntime");
    attempt_config.remove(tofu_oauth::antigravity::ATTEMPT_ACCOUNT);
    for stale_pin in FAILOVER_STRIPPED_PIN_KEYS {
        attempt_config.remove(*stale_pin);
    }
    for provider_key in FAILOVER_PROVIDER_KEYS {
        if attempt_config
            .get(*provider_key)
            .and_then(Value::as_str)
            .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
        {
            attempt_config.remove(*provider_key);
        }
    }
    let stale_model_ref = attempt_config
        .get("modelRef")
        .and_then(Value::as_object)
        .is_some_and(|mr| {
            mr.get("provider_id")
                .or_else(|| mr.get("providerId"))
                .and_then(Value::as_str)
                .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
                || mr
                    .get("model_id")
                    .or_else(|| mr.get("modelId"))
                    .and_then(Value::as_str)
                    .is_some_and(|mid| !mid.is_empty() && mid != native_model)
        });
    if stale_model_ref {
        attempt_config.remove("modelRef");
    }
    attempt_config.insert("model".into(), json!(native_model));
    attempt_config.insert(
        "_freeSupplyFailover".into(),
        json!({
            "trail": trail,
            "worktreeStatus": worktree_status,
        }),
    );
    native_model
}

/// True when the normalized continuity markers identify an autonomous or
/// background execution (delegated worker, goal run, autopilot, or automation).
pub fn is_autonomous_background(continuity: &ContinuitySpec) -> bool {
    continuity.is_delegated_worker
        || continuity.goal_run_id.is_some()
        || continuity.autopilot
        || continuity.is_automation
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_execution_spec_normalizes_camel_and_snake_case_equivalently() {
        let camel = json!({
            "model": "gpt-5.4",
            "tenantId": "acme",
            "creatorId": "openai",
            "preferredProviderId": "prov-a",
            "offeringId": "off-1",
            "deploymentId": "dep-1",
            "maxTokens": 8192,
            "temperature": 0.25,
            "disableModelFallback": true,
            "planMode": true,
            "dagNodeId": "node-7",
            "goalRunId": "goal-9",
            "autopilot": true,
            "_supplyResumeAfterMs": 123456
        });
        let snake = json!({
            "model_id": "gpt-5.4",
            "tenant_id": "acme",
            "creator_id": "openai",
            "provider_id": "prov-a",
            "offering_id": "off-1",
            "deployment_id": "dep-1",
            "max_tokens": 8192,
            "temperature": 0.25,
            "disable_model_fallback": true,
            "plan_mode": true,
            "dag_node_id": "node-7",
            "goalRunId": "goal-9",
            "autopilot": true,
            "_supplyResumeAfterMs": 123456
        });

        let a = parse_execution_spec(camel.as_object().unwrap(), "fallback", None, 1);
        let b = parse_execution_spec(snake.as_object().unwrap(), "fallback", None, 1);
        assert_eq!(a, b);
        assert_eq!(a.role, ExecutionRoleKind::TaskWorkerL2);
        assert!(a.plan_mode);
        assert!(is_autonomous_background(&a.continuity));
        assert_eq!(a.continuity.supply_resume_after_ms, Some(123456));
    }

    #[test]
    fn build_route_lookup_falls_back_to_model_ref_and_routing_object() {
        let cfg = json!({
            "routing": { "preferred_provider_id": "prov-routing" },
            "modelRef": {
                "creator_id": "anthropic",
                "offering_id": "off-ref"
            }
        });
        let lookup = build_route_lookup(42, cfg.as_object().unwrap(), "claude-sonnet");
        assert_eq!(lookup.owner_user_id, 42);
        assert_eq!(lookup.model_id, "claude-sonnet");
        assert_eq!(lookup.creator_id.as_deref(), Some("anthropic"));
        assert_eq!(
            lookup.preferred_provider_id.as_deref(),
            Some("prov-routing")
        );
        assert_eq!(lookup.offering_id.as_deref(), Some("off-ref"));
    }

    #[test]
    fn strip_for_successor_removes_all_transient_contract_keys() {
        let cfg = json!({
            "model": "m1",
            "_workerExecution": {"attempt": 1},
            "_resumeSource": "prior",
            "_supplyResumeAfterMs": 99999,
            "_supplyResumeRoutingRevision": 3,
            "_supplyResumeSourceAttemptId": "att-1",
            "planMode": true
        });
        let stripped = strip_for_successor(cfg.as_object().unwrap());
        let obj = stripped.as_object().unwrap();
        assert_eq!(obj.get("model"), Some(&json!("m1")));
        assert_eq!(obj.get("planMode"), Some(&json!(true)));
        for key in SUCCESSOR_STRIPPED_KEYS {
            assert!(!obj.contains_key(*key), "key {key} should be stripped");
        }
    }

    #[test]
    fn apply_native_failover_clears_stale_cli_pins_and_records_trail() {
        let mut cfg = json!({
            "model": "opencode/free-x",
            "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
            "offeringId": "off-old",
            "deployment_id": "dep-old",
            "preferredProviderId": "local_cli:opencode",
            "modelRef": {"provider_id": "local_cli:opencode", "model_id": "opencode/free-x"}
        })
        .as_object()
        .unwrap()
        .clone();
        let chosen = apply_native_failover(
            &mut cfg,
            "gpt-5.4".into(),
            vec![json!({"model": "opencode/free-x"})],
            "clean",
        );
        assert_eq!(chosen, "gpt-5.4");
        assert_eq!(cfg.get("model"), Some(&json!("gpt-5.4")));
        assert!(!cfg.contains_key("externalRuntime"));
        assert!(!cfg.contains_key("offeringId"));
        assert!(!cfg.contains_key("deployment_id"));
        assert!(!cfg.contains_key("preferredProviderId"));
        assert!(!cfg.contains_key("modelRef"));
        assert!(cfg.contains_key("_freeSupplyFailover"));
    }
}

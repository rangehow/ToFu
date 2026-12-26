//! Declarative change-impact rules for `test_behavior`.
//!
//! Kept separate from `test_behavior.rs` so the main planner/runner stays well
//! below the 2,000-line file-size guardrail while giving every cross-boundary
//! contract, shared crate, script, and workflow an explicit owner.

use std::collections::BTreeSet;

use crate::test_behavior::BehaviorPlan;

/// High-blast-radius shared crates whose public types, wire payloads, or
/// execution primitives flow transitively into `tofu-front-host`, `tofu-server`,
/// and `tofu-engine-e2e`. Edits here walk transitive test dependents unless
/// `--direct-only` is passed.
pub(crate) const HIGH_BLAST_RADIUS_SHARED_CRATES: &[&str] = &[
    "tofu-contracts",
    "tofu-api-contracts",
    "tofu-turn-lifecycle",
    "tofu-conversation-sync",
    "tofu-tasks",
    "tofu-storage-client",
    "tofu-model-routing",
    "tofu-compaction",
    "tofu-channels-router",
    "tofu-visual",
    "tofu-browser",
    "tofu-media-studio",
];

pub(crate) const FRONTEND_PROJECTION_BOUNDARY_TESTS: &[&str] = &[
    "frontend/src/conversation/presentation/view-model/rust-projection.fixture.test.ts",
    "frontend/src/conversation/presentation/view-model/program-blocks.test.ts",
    "frontend/src/conversation/presentation/execution-gateway.test.ts",
];

const FRONT_HOST_CONTRACT_WIRING_TARGETS: &[&str] =
    &["contract_registration", "authz_census", "streaming_census"];

const MANAGER_DEPLOY_TARGETS: &[&str] = &[
    "deploy_restart_gate",
    "deferred_restart_gate",
    "engine_identity_self_measurement",
    "manager_activation_evidence",
    "serving_artefact_honesty",
    "restart_trigger_quiesce",
];

pub(crate) fn is_high_blast_radius_shared_crate(crate_name: &str) -> bool {
    HIGH_BLAST_RADIUS_SHARED_CRATES.contains(&crate_name)
}

/// Mirrors `isProductionRustFile` in `scripts/check_chassis_guardrails.mjs` so
/// `test-behavior` triggers `guardrails-check` whenever a guarded production
/// Rust source file changes.
pub(crate) fn is_production_rust_source(rel_path: &str, inside: &str) -> bool {
    if !rel_path.ends_with(".rs") || rel_path.starts_with("packages/tofu-engine-e2e/") {
        return false;
    }
    if !inside.starts_with("src/") {
        return false;
    }
    let segments: Vec<&str> = rel_path.split('/').collect();
    for seg in &segments[..segments.len().saturating_sub(1)] {
        if matches!(
            *seg,
            "tests" | "benches" | "examples" | "target" | "vendor" | "node_modules" | ".git"
        ) || seg.starts_with("target-")
        {
            return false;
        }
    }
    let Some(base) = segments.last().copied() else {
        return false;
    };
    !(matches!(
        base,
        "build.rs" | "tests.rs" | "test_support.rs" | "test_helpers.rs" | "fixtures.rs"
    ) || base.starts_with("tests_")
        || base.starts_with("test_")
        || base.ends_with("_tests.rs")
        || base.ends_with("_test.rs")
        || base.ends_with("_test_support.rs")
        || base.ends_with("_test_helpers.rs")
        || base.starts_with("generated_")
        || base.ends_with("_generated.rs"))
}

/// Cross-layer Rust -> Frontend contract bridge: routes, resident serve
/// adapters, and shared contract crates must run frontend `typecheck` and the
/// Rust-projected tool-round fixture specs instead of zero frontend checks.
pub(crate) fn apply_rust_frontend_bridge(
    plan: &mut BehaviorPlan,
    rel_path: &str,
    owner_name: &str,
    reasons: &mut BTreeSet<String>,
) {
    let is_routes = rel_path.starts_with("packages/tofu-front-rs/host/src/routes/");
    let is_adapters = rel_path == "packages/tofu-core-rs/src/engine/serve/adapters.rs"
        || rel_path.starts_with("packages/tofu-core-rs/src/engine/serve/adapters/");
    let is_contract_crate = owner_name == "tofu-contracts" || owner_name == "tofu-api-contracts";
    if !(is_routes || is_adapters || is_contract_crate) {
        return;
    }
    plan.frontend_checks.insert("typecheck".to_owned());
    if is_routes || owner_name == "tofu-api-contracts" {
        plan.frontend_checks.insert("check:api-contract".to_owned());
    }
    for spec in FRONTEND_PROJECTION_BOUNDARY_TESTS {
        plan.vitest_related.insert((*spec).to_owned());
    }
    reasons.insert(format!(
        "{rel_path} -> Rust->Frontend bridge (typecheck + rust-projection.fixture.test.ts)"
    ));
}

fn insert_front_host_contract_wiring(plan: &mut BehaviorPlan) {
    let entry = plan
        .rust_targets
        .entry("tofu-front-host".to_owned())
        .or_default();
    for target in FRONT_HOST_CONTRACT_WIRING_TARGETS {
        entry.insert((*target).to_owned());
    }
}

/// Maps every non-Markdown `contracts/` schema to its owning crates and
/// frontend/SDK checks, with a safe fallback for any newly added schema.
pub(crate) fn plan_contract_path(
    plan: &mut BehaviorPlan,
    path: &str,
    reasons: &mut BTreeSet<String>,
) {
    plan.xtask_gates.insert("contracts".to_owned());
    plan.rust_packages.insert("tofu-contracts".to_owned());
    reasons.insert(format!("{path} -> contracts-check + tofu-contracts"));

    let rel = path.strip_prefix("contracts/").unwrap_or(path);
    let mut matched = false;

    if rel.starts_with("api_v1")
        || rel.starts_with("api_v4")
        || rel.starts_with("api_endpoint_index")
    {
        matched = true;
        plan.rust_packages.insert("tofu-api-contracts".to_owned());
        insert_front_host_contract_wiring(plan);
        plan.frontend_checks.insert("check:api-contract".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
        if rel.starts_with("api_v4") {
            plan.run_ts_sdk = true;
        }
    }
    if rel.starts_with("identity_v1") || rel.starts_with("control_rpc_v1") {
        matched = true;
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-server".to_owned());
        insert_front_host_contract_wiring(plan);
    }
    if rel.starts_with("events_v1")
        || rel.starts_with("conversation_sync")
        || rel.starts_with("conversation_lifecycle")
        || rel.starts_with("conversation_execution_identity")
        || rel.starts_with("conversation_portable_import")
        || rel.starts_with("conversation_search")
        || rel.starts_with("conversation_settings")
        || rel.starts_with("conversation_supervision")
        || rel.starts_with("swarm_messages")
        || rel.starts_with("frontend_conversation_architecture")
        || rel.starts_with("tool_result_")
    {
        matched = true;
        plan.rust_packages
            .insert("tofu-conversation-sync".to_owned());
        plan.rust_packages.insert("tofu-db".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
        for spec in FRONTEND_PROJECTION_BOUNDARY_TESTS {
            plan.vitest_related.insert((*spec).to_owned());
        }
    }
    if rel.starts_with("execution_")
        || rel.starts_with("conversation_control_")
        || rel.starts_with("command_control_")
        || rel.starts_with("worker_control_")
        || rel.starts_with("worker_job_lifecycle_")
        || rel.starts_with("durable_worker_runtime_")
        || rel.starts_with("task_event_delivery_")
        || rel.starts_with("hope_queue_policy_")
        || rel.starts_with("agent_tool_workflow_")
        || rel.starts_with("request_inspector_projection_")
        || rel.starts_with("context_registry_")
        || rel.starts_with("config_knobs_")
        || rel.starts_with("client_crash_")
        || rel.starts_with("codex_session_audit_")
        || rel.starts_with("llm_")
        || rel.starts_with("log_incident_")
        || rel.starts_with("response_file_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-server".to_owned());
        plan.rust_packages.insert("tofu-tasks".to_owned());
        if rel.starts_with("conversation_control_")
            || rel.starts_with("worker_control_")
            || rel.starts_with("worker_job_lifecycle_")
            || rel.starts_with("task_event_delivery_")
            || rel.starts_with("request_inspector_projection_")
        {
            plan.rust_packages.insert("tofu-db".to_owned());
        }
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("storage_")
        || rel.starts_with("tofudb_ir")
        || rel.starts_with("native_storage")
        || rel.starts_with("sql_authority_")
        || rel.starts_with("db_performance_")
        || rel.starts_with("generated_sqlite_import_")
        || rel.starts_with("environment_operations_storage_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-db".to_owned());
        plan.rust_packages.insert("tofu-sql-authority".to_owned());
        plan.rust_packages.insert("tofu-storage-client".to_owned());
    }
    if rel.starts_with("automation_") {
        matched = true;
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.rust_packages
            .insert("tofu-business-domains".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("myday_")
        || rel.starts_with("commercial_")
        || rel.starts_with("native_aggregate_cost_")
    {
        matched = true;
        plan.rust_packages
            .insert("tofu-business-domains".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("browser_")
        || rel.starts_with("site_knowledge_")
        || rel.starts_with("site_pack_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-browser".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        if rel.starts_with("site_") {
            plan.rust_packages.insert("tofu-search-native".to_owned());
        }
    }
    if rel.starts_with("channel_protocol_") || rel.starts_with("channels_") {
        matched = true;
        plan.rust_packages.insert("tofu-channels-router".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("router_") {
        matched = true;
        plan.rust_packages.insert("tofu-channels-router".to_owned());
        plan.rust_packages.insert("tofu-project".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("compaction_")
        || rel.starts_with("context_lineage_")
        || rel.starts_with("model_context_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-compaction".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-db".to_owned());
    }
    if rel.starts_with("episode_seal_") || rel.starts_with("era_rollup_") {
        matched = true;
        plan.rust_packages.insert("tofu-memory".to_owned());
        plan.rust_packages.insert("tofu-compaction".to_owned());
        plan.rust_packages.insert("tofu-db".to_owned());
    }
    if rel.starts_with("delivery_")
        || rel.starts_with("deliverable_")
        || rel.starts_with("project_")
        || rel.starts_with("workspace_")
        || rel.starts_with("distributed_workspace_")
        || rel.starts_with("native_workspace_")
        || rel.starts_with("artifact_review_")
        || rel.starts_with("working_facts_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-project".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        if rel.contains("dispatch_storage") || rel.starts_with("project_dispatch") {
            plan.rust_packages.insert("tofu-db".to_owned());
        }
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("desktop_")
        || rel.starts_with("node_manifest_")
        || rel.starts_with("device_routing_")
        || rel.starts_with("device_waits_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-node".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.rust_packages.insert("tofu-runtime-ops".to_owned());
    }
    if rel.starts_with("resource_policy") {
        matched = true;
        plan.rust_packages.insert("tofu-manager".to_owned());
        plan.rust_packages.insert("tofu-sql-authority".to_owned());
        plan.xtask_gates.insert("guardrails-check".to_owned());
    }
    if rel.starts_with("restart_preparation")
        || rel.starts_with("release_manifest_")
        || rel.starts_with("release_signing_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-manager".to_owned());
        plan.rust_packages.insert("tofu-cli".to_owned());
        plan.rust_packages.insert("tofu-sql-authority".to_owned());
    }
    if rel.starts_with("resource_capability_")
        || rel.starts_with("resource_fabric_")
        || rel.starts_with("resource_graph_")
        || rel.starts_with("resource_supply_")
        || rel.starts_with("service_resource_")
        || rel.starts_with("compute_patrol_")
        || rel.starts_with("network_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-resource-fabric".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
    }
    if rel.contains("model_routing")
        || rel.starts_with("model_catalog_bundle_")
        || rel.starts_with("local_model_artifacts_")
        || rel.starts_with("provider_offering_")
        || rel.starts_with("supply_resilience_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-model-routing".to_owned());
        if !rel.starts_with("api_v1") {
            plan.rust_packages.insert("tofu-front-host".to_owned());
        }
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("media_generation_") || rel.starts_with("slide_exemplar_") {
        matched = true;
        plan.rust_packages.insert("tofu-media-studio".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("oauth_") {
        matched = true;
        plan.rust_packages.insert("tofu-oauth".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("paper_") || rel.starts_with("generated/paper_build") {
        matched = true;
        plan.rust_packages.insert("tofu-paper".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("generated/file_receipts") {
        matched = true;
        plan.rust_packages.insert("tofu-project".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
    }
    if rel.starts_with("fixtures/") {
        matched = true;
        plan.rust_packages
            .insert("tofu-conversation-sync".to_owned());
        plan.rust_packages.insert("tofu-db".to_owned());
    }
    if rel.starts_with("research_")
        || rel.starts_with("experiment_")
        || rel.starts_with("experiments_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-research".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("native_agent_")
        || rel.starts_with("native_checkpoint_")
        || rel.starts_with("native_commit_watch_")
        || rel.starts_with("native_runtime_artifact_")
        || rel.starts_with("native_flow_abi_")
        || rel.starts_with("native_html_projection_abi_")
        || rel.starts_with("native_token_count_abi_")
    {
        matched = true;
        plan.rust_packages.insert("tofu-runtime".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-db".to_owned());
    }
    if rel.starts_with("native_goal_") {
        matched = true;
        plan.rust_packages.insert("tofu-orchestration".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-turn-lifecycle".to_owned());
    }
    if rel.starts_with("mcp_") {
        matched = true;
        plan.rust_packages.insert("tofu-mcp".to_owned());
        plan.rust_packages.insert("tofu-core-rs".to_owned());
    }
    if rel.starts_with("plugin_manifest_") {
        matched = true;
        plan.rust_packages.insert("tofu-core-rs".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
    }
    if rel.starts_with("trading_") {
        matched = true;
        plan.rust_packages.insert("tofu-trading".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
    }
    if rel.starts_with("rich_response_") {
        matched = true;
        plan.frontend_checks
            .insert("check:rich-response-contract".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }
    if rel.starts_with("ui_nav_targets_") {
        matched = true;
        plan.frontend_checks.insert("check:ui-nav".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
    }

    if !matched {
        // Safe fallback for any new or unmapped contract schema: verify
        // contract wiring against `tofu-front-host` and TypeScript compilation
        // in addition to `tofu-contracts` + `contracts --check`.
        insert_front_host_contract_wiring(plan);
        plan.frontend_checks.insert("typecheck".to_owned());
        reasons.insert(format!(
            "{path} -> unmapped contract fallback (tofu-contracts + contracts-check + tofu-front-host wiring)"
        ));
    }
}

/// Maps `scripts/*` edits to behavioral checks without allowing any
/// `scripts/*.mjs` or `scripts/*.cjs` change to fall through to an empty plan.
pub(crate) fn plan_script_path(
    plan: &mut BehaviorPlan,
    path: &str,
    present: &dyn Fn(&str) -> bool,
    reasons: &mut BTreeSet<String>,
) {
    let mut covered = false;
    if path.ends_with(".sh") && present(path) {
        plan.shell_syntax_checks.insert(path.to_owned());
        covered = true;
    }
    if (path.ends_with(".test.mjs") || path.ends_with(".test.cjs")) && present(path) {
        plan.node_tests.insert(path.to_owned());
        covered = true;
    }
    if path.starts_with("scripts/check_chassis_guardrails") {
        plan.xtask_gates.insert("guardrails-check".to_owned());
        let guardrail_test = "scripts/check_chassis_guardrails.test.mjs";
        if present(guardrail_test) {
            plan.node_tests.insert(guardrail_test.to_owned());
        }
        reasons.insert(format!(
            "{path} -> guardrails-check + check_chassis_guardrails.test.mjs"
        ));
        return;
    }
    if path.starts_with("scripts/check_frontend") {
        for check in [
            "check:runtime-compose",
            "check:lazy-bindings",
            "check:tdz",
            "check:reachability",
            "check:actions",
            "check:responsiveness-invariants",
            "check:node-tests",
            "typecheck",
        ] {
            plan.frontend_checks.insert(check.to_owned());
        }
        reasons.insert(format!(
            "{path} -> frontend compose/runtime checks + node-tests"
        ));
        return;
    }
    if path.starts_with("scripts/frontend_bundle_digest") {
        plan.node_tests
            .insert("tests/deploy_frontend_attestation.test.cjs".to_owned());
        let digest_test = "scripts/frontend_bundle_digest.test.mjs";
        if present(digest_test) {
            plan.node_tests.insert(digest_test.to_owned());
        }
        plan.rust_targets
            .entry("tofu-manager".to_owned())
            .or_default()
            .insert("serving_artefact_honesty".to_owned());
        reasons.insert(format!(
            "{path} -> frontend bundle digest tests + serving_artefact_honesty"
        ));
        return;
    }
    if path.contains("deploy_")
        || path.contains("release_")
        || path.contains("manager_")
        || path.contains("build_release_binaries")
    {
        for target in MANAGER_DEPLOY_TARGETS {
            plan.rust_targets
                .entry("tofu-manager".to_owned())
                .or_default()
                .insert((*target).to_owned());
        }
        if path == "scripts/deploy_local.sh" {
            let digest_test = "scripts/frontend_bundle_digest.test.mjs";
            if present(digest_test) {
                plan.node_tests.insert(digest_test.to_owned());
            }
        }
        reasons.insert(format!(
            "{path} -> shell syntax + tofu-manager restart/deploy gates"
        ));
        return;
    }
    if path.contains("runtime") || path.contains("lazy") || path.contains("tdz") {
        for check in [
            "check:runtime-compose",
            "check:lazy-bindings",
            "check:tdz",
            "check:reachability",
            "check:actions",
            "check:node-tests",
        ] {
            plan.frontend_checks.insert(check.to_owned());
        }
        covered = true;
    }
    if path.contains("settings_panels") {
        for check in [
            "check:settings-panels",
            "check:runtime-compose",
            "check:node-tests",
        ] {
            plan.frontend_checks.insert(check.to_owned());
        }
        covered = true;
    }
    if path.contains("i18n") {
        for check in [
            "check:i18n-contract",
            "check:i18n-usage",
            "check:i18n-dead-keys",
        ] {
            plan.frontend_checks.insert(check.to_owned());
        }
        covered = true;
    }
    if path.contains("style") {
        for check in [
            "check:styles-compose",
            "check:style-tokens",
            "check:timer-styles",
        ] {
            plan.frontend_checks.insert(check.to_owned());
        }
        covered = true;
    }
    if path.contains("frontend_api") {
        plan.frontend_checks.insert("check:api-contract".to_owned());
        covered = true;
    }
    if path.contains("renderer_boundaries") {
        plan.frontend_checks
            .insert("check:renderer-boundaries".to_owned());
        plan.frontend_checks.insert("check:node-tests".to_owned());
        covered = true;
    }
    if path.contains("note_presentation") {
        plan.frontend_checks
            .insert("check:note-presentation".to_owned());
        plan.frontend_checks.insert("check:note-parity".to_owned());
        plan.frontend_checks.insert("check:node-tests".to_owned());
        covered = true;
    }
    if path.contains("ui_nav") {
        plan.frontend_checks.insert("check:ui-nav".to_owned());
        plan.frontend_checks.insert("check:node-tests".to_owned());
        covered = true;
    }
    if path.contains("frontend_map") {
        plan.frontend_checks.insert("check:frontend-map".to_owned());
        covered = true;
    }
    if path.contains("vendor_assets") {
        plan.frontend_checks.insert("check:vendor".to_owned());
        plan.node_tests
            .insert("tests/frontend_vendor_assets.test.cjs".to_owned());
        covered = true;
    }
    if path.contains("responsiveness") || path.contains("ui_lab_audit") {
        plan.frontend_checks
            .insert("check:responsiveness-invariants".to_owned());
        plan.frontend_checks.insert("check:node-tests".to_owned());
        covered = true;
    }
    if path.contains("forward_proxy_auth_reuse") {
        plan.node_tests
            .insert("tests/forward_proxy_auth_reuse.test.cjs".to_owned());
        covered = true;
    }
    if path.contains("forward_proxy_response_close_guard") {
        plan.node_tests
            .insert("tests/forward_proxy_response_close_guard.test.cjs".to_owned());
        covered = true;
    }
    if path.contains("android_apk") {
        plan.node_tests
            .insert("tests/android_apk_verification.test.cjs".to_owned());
        covered = true;
    }
    if path.contains("linux_desktop_arch") {
        plan.node_tests
            .insert("tests/unix_desktop_packaging.test.cjs".to_owned());
        covered = true;
    }
    if path.contains("vite_asset")
        || path.contains("build_frontend")
        || path.contains("canary")
        || path.contains("vite_test_bundle")
        || path.contains("vite_conflict")
    {
        plan.node_tests
            .insert("tests/vite_asset_publication.test.cjs".to_owned());
        covered = true;
    }
    if !covered && (path.ends_with(".mjs") || path.ends_with(".cjs") || path.ends_with(".js")) {
        // Never allow an unmapped script under `scripts/` to silently exit 0
        // with an empty plan.
        plan.frontend_checks.insert("check:node-tests".to_owned());
        plan.xtask_gates.insert("guardrails-check".to_owned());
    }
    reasons.insert(format!("{path} -> targeted script behavioral gates"));
}

/// Handles `frontend/scripts/*`, `frontend/authoring-inputs.json`,
/// `tofu.delivery.json`, `.github/workflows/*`, `Makefile`, and `VERSION`.
pub(crate) fn plan_repo_config_and_workflow(
    plan: &mut BehaviorPlan,
    path: &str,
    present: &dyn Fn(&str) -> bool,
    reasons: &mut BTreeSet<String>,
) -> bool {
    if path.starts_with("frontend/scripts/") {
        if path.contains("rich-response") {
            plan.frontend_checks
                .insert("check:rich-response-contract".to_owned());
        } else {
            plan.frontend_checks
                .insert("check:runtime-compose".to_owned());
            plan.frontend_checks
                .insert("check:rich-response-contract".to_owned());
        }
        plan.frontend_checks.insert("check:node-tests".to_owned());
        plan.frontend_checks.insert("typecheck".to_owned());
        reasons.insert(format!(
            "{path} -> frontend script checks + typecheck + node-tests"
        ));
        return true;
    }
    if path == "frontend/authoring-inputs.json" {
        plan.frontend_checks
            .insert("check:runtime-compose".to_owned());
        plan.frontend_checks.insert("check:node-tests".to_owned());
        plan.node_tests
            .insert("tests/vite_asset_publication.test.cjs".to_owned());
        reasons.insert(format!(
            "{path} -> frontend authoring inputs compose + vite publication tests"
        ));
        return true;
    }
    if path == "tofu.delivery.json" {
        plan.rust_packages.insert("tofu-project".to_owned());
        plan.rust_packages.insert("tofu-xtask".to_owned());
        plan.xtask_gates.insert("contracts".to_owned());
        plan.xtask_gates.insert("architecture".to_owned());
        reasons.insert(
            "tofu.delivery.json -> tofu-project + tofu-xtask + contracts + architecture".to_owned(),
        );
        return true;
    }
    if path.starts_with(".github/workflows/") {
        plan.xtask_gates.insert("architecture".to_owned());
        plan.xtask_gates.insert("guardrails-check".to_owned());
        plan.xtask_gates.insert("docs-paths".to_owned());
        plan.xtask_gates.insert("package-map".to_owned());
        if path.contains("desktop") || path.contains("release") {
            for test_path in [
                "tests/windows_desktop_packaging.test.cjs",
                "tests/unix_desktop_packaging.test.cjs",
                "tests/android_apk_verification.test.cjs",
            ] {
                if present(test_path) {
                    plan.node_tests.insert(test_path.to_owned());
                }
            }
        }
        reasons.insert(format!(
            "{path} -> CI workflow structural gates (architecture + guardrails + docs/package-map)"
        ));
        return true;
    }
    if path == "Makefile" {
        plan.xtask_gates.insert("architecture".to_owned());
        reasons.insert("Makefile -> architecture gate".to_owned());
        return true;
    }
    if path == "VERSION" {
        plan.rust_packages.insert("tofu-cli".to_owned());
        plan.rust_packages.insert("tofu-front-host".to_owned());
        reasons.insert("VERSION -> tofu-cli + tofu-front-host".to_owned());
        return true;
    }
    false
}

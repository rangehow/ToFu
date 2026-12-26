//! Regression tests closing change-impact blind spots in `test_behavior`.

use std::collections::BTreeSet;
use std::path::Path;

use crate::test_behavior::{
    load_workspace_graph, plan_sources, BehaviorPlan, WorkspaceCrate, WorkspaceGraph,
};

fn plan_behavior(
    graph: &WorkspaceGraph,
    files: &[&str],
    transitive: bool,
    direct: bool,
) -> BehaviorPlan {
    let owned: Vec<String> = files.iter().map(|s| (*s).to_owned()).collect();
    plan_sources(graph, &owned, transitive, direct, None)
}

fn multi_hop_graph() -> WorkspaceGraph {
    WorkspaceGraph::from_crates(vec![
        WorkspaceCrate {
            name: "tofu-contracts".into(),
            rel_dir: "packages/tofu-contracts".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-api-contracts".into(),
            rel_dir: "packages/tofu-api-contracts".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-turn-lifecycle".into(),
            rel_dir: "packages/tofu-turn-lifecycle".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-conversation-sync".into(),
            rel_dir: "packages/tofu-conversation-sync".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-tasks".into(),
            rel_dir: "packages/tofu-tasks".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-storage-client".into(),
            rel_dir: "packages/tofu-storage-client".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-model-routing".into(),
            rel_dir: "packages/tofu-model-routing".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-compaction".into(),
            rel_dir: "packages/tofu-compaction".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-channels-router".into(),
            rel_dir: "packages/tofu-channels-router".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-visual".into(),
            rel_dir: "packages/tofu-visual".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-browser".into(),
            rel_dir: "packages/tofu-browser".into(),
            normal_deps: vec!["tofu-visual".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-media-studio".into(),
            rel_dir: "packages/tofu-media-studio".into(),
            normal_deps: vec!["tofu-visual".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-core-rs".into(),
            rel_dir: "packages/tofu-core-rs".into(),
            normal_deps: vec![
                "tofu-turn-lifecycle".into(),
                "tofu-conversation-sync".into(),
                "tofu-tasks".into(),
                "tofu-storage-client".into(),
                "tofu-model-routing".into(),
                "tofu-compaction".into(),
                "tofu-channels-router".into(),
                "tofu-browser".into(),
                "tofu-media-studio".into(),
            ],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-front-host".into(),
            rel_dir: "packages/tofu-front-rs/host".into(),
            normal_deps: vec!["tofu-api-contracts".into(), "tofu-core-rs".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::from([
                "contract_registration".into(),
                "authz_census".into(),
                "streaming_census".into(),
            ]),
        },
        WorkspaceCrate {
            name: "tofu-server".into(),
            rel_dir: "packages/tofu-server".into(),
            normal_deps: vec!["tofu-front-host".into(), "tofu-core-rs".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-engine-e2e".into(),
            rel_dir: "packages/tofu-engine-e2e".into(),
            normal_deps: vec![],
            dev_deps: vec!["tofu-server".into(), "tofu-core-rs".into()],
            test_targets: BTreeSet::new(),
        },
    ])
}

#[test]
fn high_blast_radius_shared_crates_walk_transitive_test_dependents() {
    let graph = multi_hop_graph();
    for shared in [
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
    ] {
        let src = format!("packages/{shared}/src/lib.rs");
        let plan = plan_behavior(&graph, &[&src], false, false);
        assert!(
            plan.rust_packages.contains("tofu-front-host"),
            "{shared} must transitively include tofu-front-host; got {:?}",
            plan.rust_packages
        );
        assert!(
            plan.rust_packages.contains("tofu-server"),
            "{shared} must transitively include tofu-server; got {:?}",
            plan.rust_packages
        );
        assert!(
            plan.rust_packages.contains("tofu-engine-e2e"),
            "{shared} must transitively include tofu-engine-e2e; got {:?}",
            plan.rust_packages
        );

        // Explicit --direct-only still isolates the owning crate.
        let direct = plan_behavior(&graph, &[&src], false, true);
        assert_eq!(direct.rust_packages, BTreeSet::from([shared.to_owned()]));
    }
}

#[test]
fn tofu_api_contracts_triggers_contracts_check_gate() {
    let graph = multi_hop_graph();
    let plan = plan_behavior(
        &graph,
        &["packages/tofu-api-contracts/src/route_registry.rs"],
        false,
        false,
    );
    assert!(
        plan.xtask_gates.contains("contracts"),
        "tofu-api-contracts edits must trigger contracts --check; got {:?}",
        plan.xtask_gates
    );
}

#[test]
fn rust_to_frontend_contract_bridge_triggers_typecheck_and_projection_fixture() {
    let graph = multi_hop_graph();
    let fixture =
        "frontend/src/conversation/presentation/view-model/rust-projection.fixture.test.ts";

    for path in [
        "packages/tofu-front-rs/host/src/routes/conversations/chat_control.rs",
        "packages/tofu-core-rs/src/engine/serve/adapters.rs",
        "packages/tofu-contracts/src/turn_steer.rs",
        "packages/tofu-api-contracts/src/route_registry.rs",
    ] {
        let plan = plan_behavior(&graph, &[path], false, false);
        assert!(
            plan.frontend_checks.contains("typecheck"),
            "{path} must trigger frontend typecheck; got {:?}",
            plan.frontend_checks
        );
        assert!(
            plan.vitest_related.contains(fixture),
            "{path} must trigger {fixture}; got {:?}",
            plan.vitest_related
        );
    }
}

#[test]
fn contracts_schemas_map_all_domains_and_safe_fallback() {
    let graph = multi_hop_graph();

    let automation = plan_behavior(
        &graph,
        &["contracts/automation_v1.schema.json"],
        false,
        false,
    );
    assert!(automation.rust_packages.contains("tofu-core-rs"));
    assert!(automation.rust_packages.contains("tofu-front-host"));

    let channels = plan_behavior(&graph, &["contracts/channels_v1.schema.json"], false, false);
    assert!(channels.rust_packages.contains("tofu-channels-router"));

    let compaction = plan_behavior(
        &graph,
        &["contracts/compaction_receipt_v1.schema.json"],
        false,
        false,
    );
    assert!(compaction.rust_packages.contains("tofu-compaction"));

    let delivery = plan_behavior(
        &graph,
        &["contracts/delivery_manifest_v1.schema.json"],
        false,
        false,
    );
    assert!(delivery.rust_packages.contains("tofu-project"));

    let desktop = plan_behavior(
        &graph,
        &["contracts/desktop_node_v1.schema.json"],
        false,
        false,
    );
    assert!(desktop.rust_packages.contains("tofu-node"));
    assert!(desktop.rust_packages.contains("tofu-front-host"));

    for exec_contract in [
        "contracts/execution_spec_v1.schema.json",
        "contracts/conversation_control_v1.json",
    ] {
        let exec_plan = plan_behavior(&graph, &[exec_contract], false, false);
        assert!(
            exec_plan.rust_packages.contains("tofu-core-rs"),
            "{exec_contract}: {:?}",
            exec_plan.rust_packages
        );
        assert!(
            exec_plan.rust_packages.contains("tofu-server"),
            "{exec_contract}: {:?}",
            exec_plan.rust_packages
        );
    }

    let resource_policy =
        plan_behavior(&graph, &["contracts/resource_policy_v1.json"], false, false);
    assert!(resource_policy.rust_packages.contains("tofu-manager"));
    assert!(resource_policy.xtask_gates.contains("guardrails-check"));

    // Unmapped future schema triggers safe fallback: tofu-contracts + contracts gate
    // + tofu-front-host contract wiring tests + frontend typecheck.
    let unknown = plan_behavior(
        &graph,
        &["contracts/unmapped_future_widget_v1.schema.json"],
        false,
        false,
    );
    assert!(unknown.xtask_gates.contains("contracts"));
    assert!(unknown.rust_packages.contains("tofu-contracts"));
    assert!(unknown
        .rust_targets
        .get("tofu-front-host")
        .is_some_and(|t| t.contains("contract_registration")
            && t.contains("authz_census")
            && t.contains("streaming_census")));
    assert!(unknown.frontend_checks.contains("typecheck"));
}

#[test]
fn guardrails_check_runs_on_production_rust_guardrail_scripts_baseline_and_resource_policy() {
    let graph = multi_hop_graph();

    for trigger in [
        "packages/tofu-visual/src/lib.rs",
        "scripts/check_chassis_guardrails.mjs",
        "scripts/check_chassis_guardrails.test.mjs",
        "docs/chassis_guardrails_baseline.json",
        "contracts/resource_policy_v1.json",
    ] {
        let plan = plan_behavior(&graph, &[trigger], false, false);
        assert!(
            plan.xtask_gates.contains("guardrails-check"),
            "{trigger} must schedule guardrails-check; got {:?}",
            plan.xtask_gates
        );
    }

    // Test-only Rust files under tests/ do not need guardrails-check.
    let test_only = plan_behavior(
        &graph,
        &["packages/tofu-front-rs/host/tests/authz_census.rs"],
        false,
        false,
    );
    assert!(
        !test_only.xtask_gates.contains("guardrails-check"),
        "integration-test-only edit should not require guardrails-check"
    );
}

#[test]
fn eliminates_silent_empty_plans_for_scripts_delivery_workflows_and_runtime_sections() {
    let graph = multi_hop_graph();

    for path in [
        "scripts/check_chassis_guardrails.mjs",
        "scripts/check_frontend_parallel.mjs",
        "scripts/check_frontend_responsiveness_invariants.mjs",
        "scripts/frontend_bundle_digest.mjs",
        "scripts/compose_settings_panels.mjs",
        "scripts/gen_ui_nav_targets.mjs",
        "scripts/some_future_helper.mjs",
        "frontend/scripts/generate-rich-response.mjs",
        "frontend/authoring-inputs.json",
        "tofu.delivery.json",
        ".github/workflows/ci.yml",
        "frontend/src/runtime/sections/artifacts.js",
        "static/styles.css",
    ] {
        let plan = plan_behavior(&graph, &[path], false, false);
        assert!(
            !plan.is_empty(),
            "{path} must NEVER produce an empty plan (silent exit 0)"
        );
    }

    // Guardrail script edits run both guardrails-check and its node test.
    let guardrails = plan_behavior(
        &graph,
        &["scripts/check_chassis_guardrails.mjs"],
        false,
        false,
    );
    assert!(guardrails.xtask_gates.contains("guardrails-check"));
    assert!(guardrails
        .node_tests
        .contains("scripts/check_chassis_guardrails.test.mjs"));

    // Runtime section edits must include compose checks + check:node-tests (not
    // relying solely on `vitest related --passWithNoTests` which can run 0 tests).
    let runtime_section = plan_behavior(
        &graph,
        &["frontend/src/runtime/sections/artifacts.js"],
        false,
        false,
    );
    assert!(runtime_section
        .frontend_checks
        .contains("check:runtime-compose"));
    assert!(runtime_section.frontend_checks.contains("check:node-tests"));

    // frontend/scripts/* triggers contract/compose/node checks.
    let fe_script = plan_behavior(
        &graph,
        &["frontend/scripts/generate-rich-response.mjs"],
        false,
        false,
    );
    assert!(fe_script
        .frontend_checks
        .contains("check:rich-response-contract"));
    assert!(fe_script.frontend_checks.contains("typecheck"));

    // scripts/check_frontend* triggers frontend checks + node-tests.
    let fe_check = plan_behavior(
        &graph,
        &["scripts/check_frontend_parallel.mjs"],
        false,
        false,
    );
    assert!(fe_check.frontend_checks.contains("check:runtime-compose"));
    assert!(fe_check.frontend_checks.contains("check:node-tests"));
}

#[test]
fn real_workspace_shared_crates_reach_server_or_host_dependents() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let graph = load_workspace_graph(root).expect("load workspace graph");

    for shared in [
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
        "tofu-api-contracts",
        "tofu-contracts",
    ] {
        let crate_dir = &graph
            .crates
            .get(shared)
            .unwrap_or_else(|| panic!("expected workspace crate {shared}"))
            .rel_dir;
        let src = format!("{crate_dir}/src/lib.rs");
        let plan = plan_behavior(&graph, &[&src], false, false);
        assert!(
            plan.rust_packages.contains("tofu-server"),
            "real workspace: {shared} must transitively include tofu-server; got {:?}",
            plan.rust_packages
        );
        assert!(
            plan.rust_packages.contains("tofu-engine-e2e"),
            "real workspace: {shared} must transitively include tofu-engine-e2e; got {:?}",
            plan.rust_packages
        );
    }
}

#[test]
fn every_non_markdown_file_in_contracts_dir_has_explicit_owner_mapping() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let graph = load_workspace_graph(root).expect("load workspace graph");
    let contracts_dir = root.join("contracts");
    let mut stack = vec![contracts_dir];
    let mut checked = 0usize;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read contracts dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("strip root")
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with(".md") {
                continue;
            }
            checked += 1;
            let plan = plan_behavior(&graph, &[&rel], false, false);
            assert!(
                plan.xtask_gates.contains("contracts"),
                "{rel} missing contracts gate"
            );
            assert!(
                plan.rust_packages.contains("tofu-contracts"),
                "{rel} missing tofu-contracts"
            );
            let used_fallback = plan
                .reasons
                .iter()
                .any(|r| r.contains("unmapped contract fallback"));
            assert!(
                !used_fallback,
                "{rel} fell through to unmapped contract fallback; add explicit domain mapping in test_behavior_rules.rs"
            );
        }
    }
    assert!(
        checked > 100,
        "expected >100 contract files, checked {checked}"
    );
}

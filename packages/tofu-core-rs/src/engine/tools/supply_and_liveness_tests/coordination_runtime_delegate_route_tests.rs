//! Worker delegate/follow-up route precedence tests.

use super::*;
use crate::engine::tools::coordination_runtime::{
    delegate_external_runtime_admitted, explicit_native_model_overriding_auto_cli,
    explicit_native_route_admission, is_charter_auto_external_cli_resolution,
    tool_delegate_project_work,
};

struct DelegateRouteFixture {
    output: Value,
    doc: Value,
    client: Arc<StorageV2Client>,
    _db: IsolatedDb,
    _data_root: ScratchDir,
}

fn delegate_with_work_class_fixture(
    args_extra: Value,
    personal_host: bool,
    conversation_settings: Option<Value>,
    opencode_catalog: Option<Value>,
) -> DelegateRouteFixture {
    let db = IsolatedDb::start("delegate-route");
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client"),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let data_root = ScratchDir::new("delegate-route-data");
    let proj = data_root.0.join("repo");
    init_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
    std::fs::write(
        data_root.0.join("config/auth.json"),
        json!({"mode": if personal_host { "open" } else { "multi_user" }}).to_string(),
    )
    .expect("auth mode");
    if let Some(catalog) = opencode_catalog {
        let cache_dir = data_root.0.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).expect("runtime catalog cache dir");
        std::fs::write(
            cache_dir.join(format!("opencode_u{OWNER_ID}.json")),
            catalog.to_string(),
        )
        .expect("opencode catalog cache");
    }
    seed_local_vllm_routing_authority(&client);
    let mut settings = json!({
        "model": "test-model",
        "projectPath": proj_str,
        "sessionRole": "project_coordinator_l1",
    });
    if let Some(Value::Object(extra)) = conversation_settings {
        for (k, v) in extra {
            settings[k] = v;
        }
    }
    create_conv_with_settings(&client, "coord-delegate-route", settings);
    let st_ctx = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "coord-delegate-route",
        task_id: "task-delegate-route",
        turn_id: "turn-delegate-route",
        call_id: "call-delegate-route",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st_ctx,
        workspace: &proj,
        data_root: Some(&data_root.0),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&proj_str),
        channel_outbox_wake: None,
    };
    let mut args = json!({
        "objective": "route decision behavior test",
        "project_path": proj_str,
        "use_worktree": false,
    });
    if let Value::Object(extra) = args_extra {
        for (k, v) in extra {
            args[k] = v;
        }
    }
    let run = tool_delegate_project_work(&cc, &args, &crate::engine::cancel::CancelToken::new());
    let crate::engine::types::ToolRun::Finished { output, is_error } = run else {
        panic!("expected Finished tool output");
    };
    assert!(!is_error, "delegate failed: {output}");
    let parsed: Value = serde_json::from_str(&output).expect("valid json output");
    let assignment_id = parsed["assignment_id"].as_str().expect("assignment id");
    let (_, doc, _) = find_assignment(&client, OWNER_ID, assignment_id)
        .expect("find assignment")
        .expect("assignment persisted");
    DelegateRouteFixture {
        output: parsed,
        doc,
        client,
        _db: db,
        _data_root: data_root,
    }
}

fn delegate_with_work_class(args_extra: Value, personal_host: bool) -> (Value, Value) {
    let fixture = delegate_with_work_class_fixture(args_extra, personal_host, None, None);
    (fixture.output, fixture.doc)
}

#[test]
fn delegate_local_private_selects_local_hosted_vllm_model_from_supply_plan() {
    let (output, doc) = delegate_with_work_class(
        json!({"work_class": "local_private", "resource_hints": ["vk: 1"]}),
        true,
    );
    assert_eq!(output["model"], json!("qwen2.5-7b-instruct"));
    assert_eq!(
        output["supply_resolution"],
        json!("supply_plan_tiered_cost_optimal")
    );
    let decision = &output["route_decision"];
    assert_eq!(decision["work_class"], json!("local_private"));
    assert_eq!(decision["chosen_model"], json!("qwen2.5-7b-instruct"));
    assert_eq!(decision["chosen"]["tier"], json!("local_hosted"));
    assert_eq!(decision["chosen"]["provider"], json!("vLLM (auto)"));
    assert_eq!(decision["chosen"]["runtime"], json!("tofu_native"));
    assert_eq!(decision["resource_hints"], json!(["vk: 1"]));
    assert_eq!(
        doc["route_decision"]["chosen_model"],
        json!("qwen2.5-7b-instruct")
    );
}

#[test]
fn delegate_deep_reasoning_keeps_native_owner_route() {
    let (output, doc) = delegate_with_work_class(json!({"work_class": "deep_reasoning"}), true);
    assert_eq!(output["model"], json!("test-model"));
    assert_eq!(output["supply_resolution"], json!("native_owner_route"));
    let decision = &output["route_decision"];
    assert_eq!(decision["work_class"], json!("deep_reasoning"));
    assert_eq!(decision["chosen_model"], json!("test-model"));
    assert_eq!(
        decision["chosen"]["supply_resolution"],
        json!("native_owner_route")
    );
    assert_eq!(decision["skipped"], json!([]));
    assert_eq!(doc["model"], json!("test-model"));
    assert_eq!(
        doc["route_decision"]["chosen"]["supply_resolution"],
        json!("native_owner_route")
    );
}

#[test]
fn delegate_charter_auto_still_selects_authoritative_opencode_free_model() {
    let fixture = delegate_with_work_class_fixture(
        json!({"work_class": "standard_coding"}),
        true,
        Some(json!({"model": null})),
        Some(json!({"models": [{"id": "opencode/minimax-free", "free": true}]})),
    );
    let output = &fixture.output;
    assert_eq!(
        output["model"],
        json!("opencode/minimax-free"),
        "an unconfigured Worker still auto-selects the authoritative OpenCode free model: {output}"
    );
    assert_eq!(
        output["supply_resolution"],
        json!("opencode_free_charter_auto"),
        "{output}"
    );
    assert_eq!(
        output["route_decision"]["chosen"]["runtime"],
        json!("opencode_acp"),
        "{output}"
    );
    assert_eq!(
        output["route_decision"]["chosen"]["tier"],
        json!("free"),
        "{output}"
    );
    assert_eq!(
        fixture.doc["model"],
        json!("opencode/minimax-free"),
        "{}",
        fixture.doc
    );
    assert_eq!(
        fixture.doc["external_runtime"],
        json!({"runtime": "opencode_acp", "subscription": "opencode"}),
        "{}",
        fixture.doc
    );
}

#[test]
fn delegate_explicit_native_worker_model_is_not_demoted_by_charter_auto_cli() {
    let fixture = delegate_with_work_class_fixture(
        json!({"work_class": "standard_coding"}),
        true,
        Some(json!({
            "model": "deepseek-v4.1-flash-1214",
            "workerModel": "deepseek-v4.1-flash-1214",
        })),
        Some(json!({"models": [{"id": "opencode/minimax-free", "free": true}]})),
    );
    let output = &fixture.output;
    assert_eq!(
        output["model"],
        json!("deepseek-v4.1-flash-1214"),
        "explicit R5 native worker model must remain primary: {output}"
    );
    assert_eq!(
        output["supply_resolution"],
        json!("native_owner_route"),
        "automatic charter CLI must not take over an explicit native model: {output}"
    );
    assert_eq!(
        output["route_decision"]["chosen_model"],
        json!("deepseek-v4.1-flash-1214"),
        "{output}"
    );
    assert_eq!(
        output["route_decision"]["chosen"]["runtime"],
        json!("tofu_native"),
        "{output}"
    );
    assert!(
        output.get("runtime").is_none(),
        "must not select an external CLI runtime: {output}"
    );
    assert!(
        output.get("native_fallback_model").is_none(),
        "explicit native model must not be emitted only as CLI fallback: {output}"
    );
    assert_eq!(
        fixture.doc["model"],
        json!("deepseek-v4.1-flash-1214"),
        "{}",
        fixture.doc
    );
    assert!(fixture.doc["external_runtime"].is_null(), "{}", fixture.doc);
    assert_eq!(fixture.doc["runtime"], json!("tofu"), "{}", fixture.doc);
    let attempt_config = latest_attempt_config(
        &fixture.client,
        output["worker_conversation_id"]
            .as_str()
            .expect("worker conv id"),
    );
    assert_eq!(
        attempt_config["model"],
        json!("deepseek-v4.1-flash-1214"),
        "{attempt_config}"
    );
    assert!(
        attempt_config.get("externalRuntime").is_none(),
        "{attempt_config}"
    );
}

#[test]
fn explicit_native_override_only_applies_to_charter_auto_external_cli_routes() {
    let auto_route = json!({"chosen": {"supply_resolution": "opencode_free_charter_auto"}});
    let ag_auto_route = json!({"chosen": {"supply_resolution": "antigravity_cli_charter_auto"}});
    let explicit_route = json!({"chosen": {"supply_resolution": "opencode_free_pool"}});
    let native_route = json!({"chosen": {"supply_resolution": "native_owner_route"}});
    let deepseek = "deepseek-v4.1-flash-1214";
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&auto_route), Some(deepseek)),
        Some(deepseek.to_owned())
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&ag_auto_route), Some(deepseek)),
        Some(deepseek.to_owned())
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&explicit_route), Some(deepseek)),
        None,
        "explicit runtime selections must be preserved"
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&native_route), Some(deepseek)),
        None
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&auto_route), Some("default")),
        None
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&auto_route), Some("opencode/minimax-free")),
        None
    );
    assert_eq!(
        explicit_native_model_overriding_auto_cli(Some(&auto_route), None),
        None
    );
    assert!(is_charter_auto_external_cli_resolution(
        "opencode_free_charter_auto"
    ));
    assert!(!is_charter_auto_external_cli_resolution(
        "opencode_free_pool"
    ));
    assert_eq!(
        explicit_native_route_admission(
            Some(&json!({"runtime": "opencode_acp", "subscription": "opencode"})),
            deepseek
        ),
        json!({
            "runtime": "opencode_acp",
            "subscription": "opencode",
            "kind": "external_runtime",
            "reason": "explicit_native_model_overrides_auto_cli",
            "continued_model": deepseek,
        })
    );
}

#[test]
fn delegate_standard_coding_skips_unadmitted_opencode_and_records_admission_required() {
    let (output, doc) = delegate_with_work_class(
        json!({"work_class": "standard_coding", "resource_hints": ["paired_node"]}),
        false,
    );
    let decision = &output["route_decision"];
    assert_eq!(decision["work_class"], json!("standard_coding"));
    assert_eq!(decision["chosen_model"], json!("test-model"));
    assert_ne!(decision["chosen"]["runtime"], json!("opencode_acp"));
    assert_eq!(
        decision["chosen"]["supply_resolution"],
        json!("native_owner_route")
    );
    let skipped = decision["skipped"].as_array().expect("skipped array");
    assert!(
        skipped.iter().any(
            |entry| entry["reason"] == json!("external_runtime_admission_required")
                && entry["runtime"] == json!("opencode_acp")
        ),
        "expected opencode admission skip: {skipped:?}"
    );
    assert!(
        output.get("runtime").is_none(),
        "unadmitted opencode must not be selected: {output}"
    );
    assert_eq!(
        doc["route_decision"]["skipped"][0]["reason"],
        json!("external_runtime_admission_required")
    );
}

#[test]
fn delegate_bulk_free_skips_unadmitted_opencode_and_fails_over_to_native_route() {
    let (output, _) = delegate_with_work_class(json!({"work_class": "bulk_free"}), false);
    let decision = &output["route_decision"];
    assert_eq!(decision["work_class"], json!("bulk_free"));
    assert_ne!(decision["chosen"]["runtime"], json!("opencode_acp"));
    assert_eq!(decision["chosen"]["runtime"], json!("tofu_native"));
    assert_eq!(decision["chosen_model"], json!("qwen2.5-7b-instruct"));
    assert_eq!(decision["chosen"]["tier"], json!("local_hosted"));
    assert_eq!(output["model"], json!("qwen2.5-7b-instruct"));
    assert_eq!(
        output["supply_resolution"],
        json!("supply_plan_tiered_cost_optimal")
    );
    let skipped = decision["skipped"].as_array().expect("skipped array");
    assert!(skipped
        .iter()
        .any(|entry| entry["reason"] == json!("external_runtime_admission_required")));
}

#[test]
fn delegate_external_runtime_admission_precheck_matches_antigravity_gate() {
    let tmp = ScratchDir::new("admission-precheck");
    std::fs::create_dir_all(tmp.0.join("config")).expect("config dir");
    std::fs::write(
        tmp.0.join("config/auth.json"),
        json!({"mode": "open"}).to_string(),
    )
    .expect("auth");
    assert_eq!(
        delegate_external_runtime_admitted(Some(&tmp.0), 1),
        cfg!(unix)
    );
    assert!(!delegate_external_runtime_admitted(Some(&tmp.0), 2));
    std::fs::write(
        tmp.0.join("config/auth.json"),
        json!({"mode": "multi_user"}).to_string(),
    )
    .expect("auth");
    assert!(!delegate_external_runtime_admitted(Some(&tmp.0), 1));
}

#[test]
fn followup_dispatch_converts_unadmitted_external_runtime_to_native_before_attempt() {
    let db = IsolatedDb::start("followup-admit-native");
    let proxy = FaultProxy::start(db.port);
    let client = Arc::new(proxy.client());
    let data_root = ScratchDir::new("followup-admit-native-data");
    std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
    std::fs::write(
        data_root.0.join("config/auth.json"),
        json!({"mode": "multi_user"}).to_string(),
    )
    .expect("auth");
    let proj = data_root.0.join("repo");
    init_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv(
        &client,
        "coord-followup",
        &proj_str,
        "project_coordinator_l1",
    );
    create_conv(&client, "worker-followup", &proj_str, "task_worker_l2");
    seed_assignment(
        &client,
        &worker_assignment_key(OWNER_ID, "asgn-followup-native"),
        json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-followup-native",
            "parent_conversation_id": "coord-followup",
            "worker_conversation_id": "worker-followup",
            "project_path": proj_str,
            "workspace": proj_str,
            "title": "Follow-up route admission",
            "status": "pending",
            "attempt_id": "",
            "turn_id": "",
            "model": "opencode/big-pickle",
            "native_fallback_model": "test-model",
            "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
        }),
    );
    let st_ctx = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "coord-followup",
        task_id: "task-coord-followup",
        turn_id: "turn-coord-followup",
        call_id: "call-followup",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st_ctx,
        workspace: &proj,
        data_root: Some(&data_root.0),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&proj_str),
        channel_outbox_wake: None,
    };
    let output = tool_json_output(
        tool_dispatch_project_assignment(
            &cc,
            &json!({
                "assignment_id": "asgn-followup-native",
                "instruction": "continue the remaining work",
            }),
        ),
        "followup native route",
    );
    assert_eq!(output["ok"], json!(true), "{output}");
    assert_eq!(
        output["route_admission"]["reason"],
        json!("external_runtime_admission_required"),
        "{output}"
    );
    assert_eq!(
        output["route_admission"]["continued_model"],
        json!("test-model"),
        "{output}"
    );
    let attempt_config = latest_attempt_config(&client, "worker-followup");
    assert!(
        attempt_config.get("externalRuntime").is_none(),
        "unadmitted external runtime must not reach the Attempt: {attempt_config}"
    );
    assert_eq!(
        attempt_config["model"],
        json!("test-model"),
        "{attempt_config}"
    );
    assert_eq!(
        attempt_config["sessionRole"],
        json!("task_worker_l2"),
        "{attempt_config}"
    );
    let doc = find_assignment(&client, OWNER_ID, "asgn-followup-native")
        .expect("find assignment")
        .expect("assignment persisted")
        .1;
    assert_eq!(doc["status"], json!("running"), "{doc}");
    assert_eq!(
        doc["dispatch_route_admission"]["reason"],
        json!("external_runtime_admission_required"),
        "{doc}"
    );
}

#[test]
fn followup_dispatch_keeps_explicit_native_model_for_charter_auto_cli_route() {
    let db = IsolatedDb::start("followup-auto-cli-explicit-native");
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client"),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let data_root = ScratchDir::new("followup-auto-cli-native-data");
    std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
    std::fs::write(
        data_root.0.join("config/auth.json"),
        json!({"mode": "open"}).to_string(),
    )
    .expect("auth");
    let proj = data_root.0.join("repo");
    init_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv_with_settings(
        &client,
        "coord-followup-auto-cli",
        json!({
            "model": "deepseek-v4.1-flash-1214",
            "workerModel": "deepseek-v4.1-flash-1214",
            "projectPath": proj_str,
            "sessionRole": "project_coordinator_l1",
        }),
    );
    create_conv_with_settings(
        &client,
        "worker-followup-auto-cli",
        json!({
            "model": "opencode/minimax-free",
            "projectPath": proj_str,
            "sessionRole": "task_worker_l2",
        }),
    );
    seed_assignment(
        &client,
        &worker_assignment_key(OWNER_ID, "asgn-followup-auto-cli"),
        json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-followup-auto-cli",
            "parent_conversation_id": "coord-followup-auto-cli",
            "worker_conversation_id": "worker-followup-auto-cli",
            "project_path": proj_str,
            "workspace": proj_str,
            "title": "Follow-up explicit native route",
            "status": "pending",
            "attempt_id": "",
            "turn_id": "",
            "model": "opencode/minimax-free",
            "native_fallback_model": "deepseek-v4.1-flash-1214",
            "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
            "route_decision": {
                "chosen": {
                    "model": "opencode/minimax-free",
                    "runtime": "opencode_acp",
                    "supply_resolution": "opencode_free_charter_auto",
                }
            },
        }),
    );
    let st_ctx = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "coord-followup-auto-cli",
        task_id: "task-coord-followup-auto-cli",
        turn_id: "turn-coord-followup-auto-cli",
        call_id: "call-followup-auto-cli",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st_ctx,
        workspace: &proj,
        data_root: Some(&data_root.0),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&proj_str),
        channel_outbox_wake: None,
    };
    let output = tool_json_output(
        tool_dispatch_project_assignment(
            &cc,
            &json!({
                "assignment_id": "asgn-followup-auto-cli",
                "instruction": "continue the remaining work",
            }),
        ),
        "followup explicit native route",
    );
    assert_eq!(output["ok"], json!(true), "{output}");
    let attempt_config = latest_attempt_config(&client, "worker-followup-auto-cli");
    assert_eq!(
        attempt_config["model"],
        json!("deepseek-v4.1-flash-1214"),
        "continuation must keep the explicit native model: {attempt_config}"
    );
    assert!(
        attempt_config.get("externalRuntime").is_none(),
        "automatic charter CLI must not override the explicit native model: {attempt_config}"
    );
    let doc = find_assignment(&client, OWNER_ID, "asgn-followup-auto-cli")
        .expect("find assignment")
        .expect("assignment persisted")
        .1;
    assert_eq!(doc["status"], json!("running"), "{doc}");
    assert_eq!(
        doc["dispatch_route_admission"]["reason"],
        json!("explicit_native_model_overrides_auto_cli"),
        "{doc}"
    );
}

#[test]
fn followup_dispatch_preserves_explicit_external_runtime_route() {
    let db = IsolatedDb::start("followup-explicit-cli-route");
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            db.port,
            SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .expect("storage client"),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let data_root = ScratchDir::new("followup-explicit-cli-route-data");
    std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
    std::fs::write(
        data_root.0.join("config/auth.json"),
        json!({"mode": "open"}).to_string(),
    )
    .expect("auth");
    let proj = data_root.0.join("repo");
    init_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv_with_settings(
        &client,
        "coord-followup-explicit-cli",
        json!({
            "model": "deepseek-v4.1-flash-1214",
            "workerModel": "deepseek-v4.1-flash-1214",
            "projectPath": proj_str,
            "sessionRole": "project_coordinator_l1",
        }),
    );
    create_conv_with_settings(
        &client,
        "worker-followup-explicit-cli",
        json!({
            "model": "opencode/minimax-free",
            "projectPath": proj_str,
            "sessionRole": "task_worker_l2",
        }),
    );
    seed_assignment(
        &client,
        &worker_assignment_key(OWNER_ID, "asgn-followup-explicit-cli"),
        json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-followup-explicit-cli",
            "parent_conversation_id": "coord-followup-explicit-cli",
            "worker_conversation_id": "worker-followup-explicit-cli",
            "project_path": proj_str,
            "workspace": proj_str,
            "title": "Follow-up explicit CLI route",
            "status": "pending",
            "attempt_id": "",
            "turn_id": "",
            "model": "opencode/minimax-free",
            "native_fallback_model": "deepseek-v4.1-flash-1214",
            "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
            "route_decision": {
                "chosen": {
                    "model": "opencode/minimax-free",
                    "runtime": "opencode_acp",
                    "supply_resolution": "opencode_free_pool",
                }
            },
        }),
    );
    let st_ctx = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "coord-followup-explicit-cli",
        task_id: "task-coord-followup-explicit-cli",
        turn_id: "turn-coord-followup-explicit-cli",
        call_id: "call-followup-explicit-cli",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st_ctx,
        workspace: &proj,
        data_root: Some(&data_root.0),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&proj_str),
        channel_outbox_wake: None,
    };
    let output = tool_json_output(
        tool_dispatch_project_assignment(
            &cc,
            &json!({
                "assignment_id": "asgn-followup-explicit-cli",
                "instruction": "continue on the explicitly selected runtime",
            }),
        ),
        "followup explicit CLI route",
    );
    assert_eq!(output["ok"], json!(true), "{output}");
    let attempt_config = latest_attempt_config(&client, "worker-followup-explicit-cli");
    assert_eq!(
        attempt_config["model"],
        json!("opencode/minimax-free"),
        "{attempt_config}"
    );
    assert_eq!(
        attempt_config["externalRuntime"],
        json!({"runtime": "opencode_acp", "subscription": "opencode"}),
        "explicitly selected external runtime must not be switched silently: {attempt_config}"
    );
}

#[test]
fn followup_dispatch_refuses_unadmitted_external_runtime_without_native_route() {
    let db = IsolatedDb::start("followup-refuse-no-native");
    let proxy = FaultProxy::start(db.port);
    let client = Arc::new(proxy.client());
    let data_root = ScratchDir::new("followup-refuse-no-native-data");
    std::fs::create_dir_all(data_root.0.join("config")).expect("config dir");
    std::fs::write(
        data_root.0.join("config/auth.json"),
        json!({"mode": "multi_user"}).to_string(),
    )
    .expect("auth");
    let proj = data_root.0.join("repo");
    init_repo(&proj);
    let proj_str = normalize_project_path(&proj.to_string_lossy());
    create_conv_with_settings(
        &client,
        "coord-followup-none",
        json!({"projectPath": proj_str, "sessionRole": "project_coordinator_l1"}),
    );
    create_conv_with_settings(
        &client,
        "worker-followup-none",
        json!({"projectPath": proj_str, "sessionRole": "task_worker_l2"}),
    );
    seed_assignment(
        &client,
        &worker_assignment_key(OWNER_ID, "asgn-followup-none"),
        json!({
            "owner": OWNER_ID,
            "assignment_id": "asgn-followup-none",
            "parent_conversation_id": "coord-followup-none",
            "worker_conversation_id": "worker-followup-none",
            "project_path": proj_str,
            "workspace": proj_str,
            "title": "Follow-up no native route",
            "status": "pending",
            "attempt_id": "",
            "turn_id": "",
            "model": "opencode/big-pickle",
            "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
        }),
    );
    let st_ctx = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "coord-followup-none",
        task_id: "task-coord-followup-none",
        turn_id: "turn-coord-followup-none",
        call_id: "call-followup-none",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let cc = CoordinationContext {
        storage: &st_ctx,
        workspace: &proj,
        data_root: Some(&data_root.0),
        role: SessionRole::ProjectCoordinatorL1,
        registry: None,
        human_gates: None,
        bound_project_path: Some(&proj_str),
        channel_outbox_wake: None,
    };
    let crate::engine::types::ToolRun::Finished { output, is_error } =
        tool_dispatch_project_assignment(
            &cc,
            &json!({
                "assignment_id": "asgn-followup-none",
                "instruction": "continue without any route",
            }),
        )
    else {
        panic!("expected Finished tool output");
    };
    assert!(is_error, "expected explicit refusal, got: {output}");
    assert!(
        output.contains("external_runtime_admission_required"),
        "{output}"
    );
    let doc = find_assignment(&client, OWNER_ID, "asgn-followup-none")
        .expect("find assignment")
        .expect("assignment persisted")
        .1;
    assert_eq!(doc["status"], json!("pending"), "{doc}");
    assert_eq!(doc["attempt_id"], json!(""), "{doc}");
    let turns = client
        .query(
            "turn.list",
            json!({
                "conversation_id": "worker-followup-none",
                "user_id": OWNER_ID,
                "include_projection": false,
            })
            .as_object(),
            None,
            None,
        )
        .expect("turn.list");
    assert!(
        !turns
            .as_array()
            .expect("turns array")
            .iter()
            .any(|turn| turn["kind"] == json!("reply")),
        "refused dispatch must not create a reply attempt: {turns}"
    );
}

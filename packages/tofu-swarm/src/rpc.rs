//! Stateful JSON RPC dispatcher for `tofu-swarm-cli` and in-process embedding.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::artifact_store::{format_artifact_summary, ArtifactEntry, ArtifactStoreEngine};
use crate::contracts::{
    canonical_json, expand_agent_templates, output_contract_text, parse_structured_answer,
    swarm_archive_result, swarm_mailbox_key, swarm_run_result_key, validate_output_schema,
    worker_message_contracts, worker_message_tool, CONTRACT_ERROR_MAX_CHARS,
    OUTPUT_SCHEMA_MAX_CHARS, SWARM_RUN_RESULT_FIELDS,
};
use crate::dag::{
    dedup_specs, format_dependency_evidence, propagate_blocked_descendants,
    resolve_execution_order, CompletedDepInfo, DagSpecNode, DedupSpecInput, ExistingSpecSummary,
    SchedulerDagState,
};
use crate::execution::{
    appended_messages, build_continue_parent_cfg, build_persist_config, build_run_result_record,
    build_spawn_more_event, build_spawn_parent_cfg, check_existing_session_orchestration,
    check_native_actor_checkpoints_needed, checkpoint_marker, classify_tool_exception, env_truthy,
    intersect_continue_roots, normalize_spawn_limits, normalize_spawn_specs, parse_await_tool_args,
    parse_get_agent_result_args, plan_archive_snapshot, plan_child_execution_limits,
    plan_stale_session_cleanup, presence_edited_path, project_tool_event, spawn_launch_handle,
    swarm_key_for, swarm_tool_error, validate_agent_page_response, validate_log_components,
    validate_resumable_rows, validate_retained_assignment_context, validate_run_result_record,
    ExecutionAccountingEngine, ProgressBeaconState,
};
use crate::lifecycle_core::{
    build_active_swarm_summary, build_admit_handoff_payload, build_rebind_continue_payload,
    build_rebuild_tool_cfg, build_retained_manage_error, build_retained_read_result,
    build_rollback_config, build_run_identity, build_startup_execution_parent,
    check_dispose_run_receipt, check_sql_scope_match, check_sql_session_current,
    check_terminated_recovery_allowed, classify_retirement_outcome, diff_mailbox_messages,
    extract_session_owner_task, format_failure_signature, format_surviving_command_error,
    normalize_prune_entry_limit, normalize_timeout, plan_inject_messages, plan_retire_previous_run,
    plan_stage_tool_results, plan_stop_swarm_agent, project_continuation_header,
    retired_aliases_to_prune, scan_snapshot_turn_page, stamp_turn_projection,
    summarize_autocontinue_updates, validate_agent_state_row, validate_continue_tool_receipt,
    validate_rebind_continue_response, validate_recover_session_row,
};
use crate::messages::{
    apply_launch_outcome, build_retained_receipt, check_retained_owned_session, classify_launch,
    decode_mailbox, format_message_service_read, html_escape, idle_coordinator_action,
    launch_lookup, mailbox_key, mailbox_transition, message_recovery_action,
    msg_service_execution_ended, msg_service_validate_uncreated_session, project_mailbox_receipts,
    receipt_fields, render_agent_message_xml, retained_build_new_record,
    retained_finish_assignment, retained_format_assign_response, retained_key,
    retained_msg_compact_launch, retained_msg_reserve, retained_msg_resolve_witness,
    retained_msg_save_outcome, retained_prefix, retained_public_view, retained_roster_value,
    retained_scope_for, retained_transition, retained_validate_assign_args,
    retained_validate_index_row, retained_validate_list_page, retained_validate_promote,
    retained_validate_record, run_msg_submit_transition, run_msg_validate_target_session,
    team_guidance, team_message_key, uuid5_url, validate_message, validate_message_service_args,
    validate_retained_message_args, MessageLimits, ResidentReceiptsStore,
};
use crate::orchestrator_core::{
    build_agent_start_event, build_artifact_hint, build_assignment_context,
    build_await_completed_payloads, build_await_pending_input_response, build_named_swarm_error,
    build_parent_task_proxy, build_retained_proxy_parent, build_role_policy, build_spawning_event,
    check_idle_timeout_trigger, check_session_matches_task, compute_checkpoint_state,
    evaluate_delivery_settled, evaluate_wait_covers_pending, filter_by_name_maps,
    format_artifact_tool_reply, format_message_error_result, normalize_master_limits,
    normalize_terminal_status, plan_invocation_event, plan_rehydrate_surviving_candidates,
    plan_run_one_step, prepare_agent_tools, settle_invocation_outcome, validate_assignment_specs,
};
use crate::presentation::{
    bounded_browser_tool_call, bounded_browser_tool_timeline, bounded_timeline_call,
    count_file_writes, fit_timeline_byte_budget, flow_canonical_public_round,
    flow_structured_result_meta, fully_stripped, json_bytes, safe_flow_image_uri,
    sanitize_flow_public_value, snapshot_tool_timeline, strip_detail, swarm_snapshot_for_browser,
    SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES, SWARM_TOOL_ARGS_BRIEF_CHARS, SWARM_TOOL_NAME_CHARS,
    SWARM_TOOL_TIMELINE_DETAIL_CHARS, SWARM_TOOL_TIMELINE_JSON_BYTES,
    SWARM_TOOL_TIMELINE_ROW_LIMIT,
};
use crate::recovery::{
    build_autocontinue_input_projection, check_continue_recovery_stage, check_detached_recovery,
    check_restart_source_attempt, check_sql_current_attempt, check_sql_current_run,
    checkpoint_recovery_error, compute_delivery_dependencies, continuation_command_id,
    durable_chain_allows, filter_delivery_hints, interrupted_tool_calls,
    project_continue_source_snapshot, project_recovered_agent_result, project_recovered_run_result,
    settle_interrupted_tool_round, validate_authority_turn_page,
    validate_workspace_execution_context,
};
use crate::registry::{
    agent_roles, artifact_tool_schemas, build_control_tool_schemas, build_spawn_agents_description,
    catalog_has_spawn_agents, filter_read_only_swarm_tools, filter_scoped_tools_for_spec,
    format_role_catalogue, project_multi_agent_wire_tools, resolve_multi_agent_backend,
    resolve_spawnable_role, scope_tools_for_role, CATALOGUE_EXCLUDED_ROLES,
    READ_ONLY_AGENT_EXTRA_BAN, SPAWN_AGENTS_NAME, SUB_AGENT_DENYLIST,
};
use crate::result_format::{
    compress_result, format_commas, format_sub_results_for_master, swarm_event_to_dict,
    swarm_event_to_legacy_fields, validate_subtask_spec_dict, MasterFormatItem,
    MAX_COMPRESSED_RESULT_CHARS,
};
use crate::snapshot::{
    agent_status_counts, build_agent_complete_event, build_agent_snapshot,
    build_await_from_disk_response, build_await_nothing_to_wait_note, build_await_response,
    build_await_terminated_note, build_await_timeout_diagnosis, build_get_agent_result_response,
    build_master_status, build_resident_swarm_status, checkpoint_outcome, compute_driver_outcome,
    filter_snapshot, last_assistant_text, matching_snapshot_ids, pending_status_fields,
    plan_await_state, plan_rehydrate_agents, project_persisted_swarm_status,
    project_recorded_run_status, result_output_fields, round_handle, round_handle_ids, run_id,
    snapshot_version, stamp_round, unsettled_status, unwrap_result_payload,
};

/// Persistent stateful registry for a `tofu-swarm-cli jsonl` session or embedded host.
#[derive(Debug, Default)]
pub struct RpcState {
    next_handle: u64,
    artifact_stores: HashMap<u64, ArtifactStoreEngine>,
    scheduler_dags: HashMap<u64, SchedulerDagState>,
    execution_gates: HashMap<u64, ExecutionAccountingEngine>,
    beacons: HashMap<u64, ProgressBeaconState>,
    resident_receipts: ResidentReceiptsStore,
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string field '{key}'"))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn str_or<'a>(payload: &'a Value, key: &str, default: &'a str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn u64_field(payload: &Value, key: &str) -> Result<u64, String> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing or invalid u64 field '{key}'"))
}

fn i64_or(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn usize_or(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn f64_or(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn bool_or(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn str_set(payload: &Value, key: &str) -> HashSet<String> {
    str_vec(payload, key).into_iter().collect()
}

fn val_slice(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn map_field(payload: &Value, key: &str) -> Map<String, Value> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn parse_limits(payload: &Value) -> Result<MessageLimits, String> {
    match payload.get("limits") {
        Some(v) if !v.is_null() => serde_json::from_value::<MessageLimits>(v.clone())
            .map_err(|e| format!("invalid limits: {e}")),
        _ => Ok(MessageLimits {
            message_chars: 16_000,
            message_bytes: 65_536,
            messages_per_run: 100,
            batch_size: 20,
            cas_attempts: 8,
        }),
    }
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }

    pub fn dispatch_op(&mut self, op: &str, payload: &Value) -> Result<Value, String> {
        match op {
            "health" | "ping" => Ok(json!({"ok": true, "crate": "tofu-swarm"})),
            "dag" => self.dispatch_dag(payload),
            "contracts" => self.dispatch_contracts(payload),
            "presentation" => self.dispatch_presentation(payload),
            "result_format" => self.dispatch_result_format(payload),
            "registry" => self.dispatch_registry(payload),
            "snapshot" => self.dispatch_snapshot(payload),
            "artifact_store" => self.dispatch_artifact_store(payload),
            "messages" => self.dispatch_messages(payload),
            "recovery" => self.dispatch_recovery(payload),
            "execution" => self.dispatch_execution(payload),
            "orchestrator" => self.dispatch_orchestrator(payload),
            "lifecycle" => self.dispatch_lifecycle(payload),
            other => Err(format!("unknown op: {other}")),
        }
    }

    fn dispatch_dag(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "resolve_execution_order" => {
                let specs: Vec<DagSpecNode> = serde_json::from_value(
                    payload.get("specs").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("invalid specs: {e}"))?;
                match resolve_execution_order(&specs) {
                    Ok(waves) => Ok(json!({"ok": true, "waves": waves})),
                    Err(msg) => Ok(json!({"ok": false, "error_kind": "cycle", "message": msg})),
                }
            }
            "dedup_specs" => {
                let candidates: Vec<DedupSpecInput> = serde_json::from_value(
                    payload
                        .get("candidates")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("invalid candidates: {e}"))?;
                let existing: Vec<ExistingSpecSummary> = serde_json::from_value(
                    payload
                        .get("existing")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("invalid existing: {e}"))?;
                let has_before = bool_or(payload, "has_before_enqueue", false);
                let res = dedup_specs(&candidates, &existing, has_before);
                serde_json::to_value(res).map_err(|e| format!("encode dedup: {e}"))
            }
            "propagate_blocked_descendants" => {
                let specs: Vec<DagSpecNode> = serde_json::from_value(
                    payload.get("specs").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("invalid specs: {e}"))?;
                let mut initial: HashMap<String, (String, String)> = HashMap::new();
                if let Some(obj) = payload.get("initial_blocked").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(arr) = v.as_array() {
                            let s0 = arr.first().and_then(Value::as_str).unwrap_or("").to_owned();
                            let s1 = arr.get(1).and_then(Value::as_str).unwrap_or("").to_owned();
                            initial.insert(k.clone(), (s0, s1));
                        }
                    }
                }
                let out = propagate_blocked_descendants(&specs, &initial);
                let mut map = Map::new();
                for (k, (status, reason)) in out {
                    map.insert(k, json!([status, reason]));
                }
                Ok(Value::Object(map))
            }
            "format_dependency_evidence" => {
                let depends_on = str_vec(payload, "depends_on");
                let completed: HashMap<String, CompletedDepInfo> = serde_json::from_value(
                    payload
                        .get("completed")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                )
                .map_err(|e| format!("invalid completed: {e}"))?;
                Ok(json!(format_dependency_evidence(&depends_on, &completed)))
            }
            "create" => {
                let id = self.alloc_handle();
                self.scheduler_dags.insert(id, SchedulerDagState::new());
                Ok(json!({"handle": id}))
            }
            "drop" => {
                let id = u64_field(payload, "handle")?;
                self.scheduler_dags.remove(&id);
                Ok(json!({"ok": true}))
            }
            "preload_completed" => {
                let id = u64_field(payload, "handle")?;
                let ids = str_vec(payload, "ids");
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                st.preload_completed(&ids);
                Ok(json!({"ok": true}))
            }
            "enqueue" => {
                let id = u64_field(payload, "handle")?;
                let spec_id = req_str(payload, "spec_id")?.to_owned();
                let depends_on = str_vec(payload, "depends_on");
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                let seq = st.enqueue(spec_id, &depends_on);
                Ok(json!({"seq": seq}))
            }
            "reserve_ready" => {
                let id = u64_field(payload, "handle")?;
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                let ready = st.reserve_ready();
                Ok(json!({"ready": ready}))
            }
            "release_dependents" => {
                let id = u64_field(payload, "handle")?;
                let spec_id = req_str(payload, "spec_id")?;
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                st.release_dependents(spec_id);
                Ok(json!({"ok": true}))
            }
            "record_completion" => {
                let id = u64_field(payload, "handle")?;
                let spec_id = req_str(payload, "spec_id")?;
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                let ready = st.record_completion(spec_id);
                Ok(json!({"ready": ready}))
            }
            "cancel_pending_spec" => {
                let id = u64_field(payload, "handle")?;
                let spec_id = req_str(payload, "spec_id")?;
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                let seq = st.cancel_pending_spec(spec_id);
                Ok(json!({"seq": seq}))
            }
            "cancel_all_pending" => {
                let id = u64_field(payload, "handle")?;
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                let cancelled = st.cancel_all_pending();
                Ok(json!({"cancelled": cancelled}))
            }
            "drop_running" => {
                let id = u64_field(payload, "handle")?;
                let spec_ids = str_vec(payload, "spec_ids");
                let st = self
                    .scheduler_dags
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                st.drop_running(&spec_ids);
                Ok(json!({"ok": true}))
            }
            "counts" => {
                let id = u64_field(payload, "handle")?;
                let st = self
                    .scheduler_dags
                    .get(&id)
                    .ok_or_else(|| format!("unknown dag handle {id}"))?;
                Ok(st.counts())
            }
            other => Err(format!("unknown dag action: {other}")),
        }
    }

    fn dispatch_contracts(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "constants" => Ok(json!({
                "OUTPUT_SCHEMA_MAX_CHARS": OUTPUT_SCHEMA_MAX_CHARS,
                "CONTRACT_ERROR_MAX_CHARS": CONTRACT_ERROR_MAX_CHARS,
                "SWARM_RUN_RESULT_FIELDS": SWARM_RUN_RESULT_FIELDS,
            })),
            "expand_agent_templates" => {
                let templates = payload.get("templates").unwrap_or(&Value::Null);
                let agents = val_slice(payload, "agents");
                match expand_agent_templates(templates, &agents) {
                    Ok(out) => Ok(json!({"ok": true, "agents": out})),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "spawn_contract",
                        "code": e.code,
                        "message": e.message,
                        "next_action": e.next_action,
                    })),
                }
            }
            "validate_output_schema" => {
                let schema = payload.get("schema").unwrap_or(&Value::Null);
                match validate_output_schema(schema) {
                    Ok(()) => Ok(json!({"ok": true})),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "spawn_contract",
                        "code": e.code,
                        "message": e.message,
                        "next_action": e.next_action,
                    })),
                }
            }
            "canonical_json" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(canonical_json(value)))
            }
            "output_contract_text" => {
                let schema = payload.get("schema").unwrap_or(&Value::Null);
                Ok(json!(output_contract_text(schema)))
            }
            "parse_structured_answer" => {
                let text = payload.get("text").unwrap_or(&Value::Null);
                let schema = payload.get("schema").unwrap_or(&Value::Null);
                let (parsed, err) = parse_structured_answer(text, schema);
                Ok(json!({"value": parsed, "error": err}))
            }
            "worker_message_tool" => {
                let tool = payload.get("tool").unwrap_or(&Value::Null);
                let contract = payload.get("contract").unwrap_or(&Value::Null);
                worker_message_tool(tool, contract)
            }
            "worker_message_contracts" => {
                let documents = payload.get("documents").unwrap_or(&Value::Null);
                let contract = payload.get("contract").unwrap_or(&Value::Null);
                worker_message_contracts(documents, contract)
            }
            "swarm_mailbox_key" => {
                let owner = i64_or(payload, "owner", 0);
                let tenant = str_or(payload, "tenant", "");
                let conversation = str_or(payload, "conversation", "");
                let run = str_or(payload, "run", "");
                let agent = str_or(payload, "agent", "");
                Ok(json!(swarm_mailbox_key(
                    owner,
                    tenant,
                    conversation,
                    run,
                    agent
                )))
            }
            "swarm_run_result_key" => {
                let owner = i64_or(payload, "owner", 0);
                let run = str_or(payload, "run", "");
                let agent = str_or(payload, "agent", "");
                Ok(json!(swarm_run_result_key(owner, run, agent)))
            }
            "swarm_archive_result" => {
                let result = map_field(payload, "result");
                let rounds_used = payload.get("rounds_used").and_then(Value::as_i64);
                Ok(Value::Object(swarm_archive_result(&result, rounds_used)))
            }
            other => Err(format!("unknown contracts action: {other}")),
        }
    }

    fn dispatch_presentation(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "constants" => Ok(json!({
                "SWARM_TOOL_TIMELINE_ROW_LIMIT": SWARM_TOOL_TIMELINE_ROW_LIMIT,
                "SWARM_TOOL_TIMELINE_DETAIL_CHARS": SWARM_TOOL_TIMELINE_DETAIL_CHARS,
                "SWARM_TOOL_TIMELINE_JSON_BYTES": SWARM_TOOL_TIMELINE_JSON_BYTES,
                "SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES": SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES,
                "SWARM_TOOL_NAME_CHARS": SWARM_TOOL_NAME_CHARS,
                "SWARM_TOOL_ARGS_BRIEF_CHARS": SWARM_TOOL_ARGS_BRIEF_CHARS,
            })),
            "json_bytes" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(json_bytes(value)))
            }
            "bounded_browser_tool_call" => {
                let source = payload.get("source").unwrap_or(&Value::Null);
                Ok(bounded_browser_tool_call(source).unwrap_or(Value::Null))
            }
            "bounded_timeline_call" => {
                let entry = payload.get("entry").unwrap_or(&Value::Null);
                let name = str_or(payload, "name", "");
                Ok(bounded_timeline_call(entry, name))
            }
            "strip_detail" => {
                let mut call = map_field(payload, "call");
                let field = req_str(payload, "field")?;
                let text = req_str(payload, "text")?;
                let delta = strip_detail(&mut call, field, text);
                Ok(json!({"call": Value::Object(call), "delta": delta}))
            }
            "fully_stripped" => {
                let calls = val_slice(payload, "tool_calls");
                let (stripped, size) = fully_stripped(&calls);
                Ok(json!({"calls": stripped, "size": size}))
            }
            "fit_timeline_byte_budget" => {
                let calls = val_slice(payload, "calls");
                let omitted = usize_or(payload, "omitted", 0);
                let budget_bytes =
                    usize_or(payload, "budget_bytes", SWARM_TOOL_TIMELINE_JSON_BYTES);
                let res = fit_timeline_byte_budget(calls, omitted, budget_bytes);
                Ok(json!({
                    "calls": res.calls,
                    "omitted": res.omitted,
                    "used_bulk": res.used_bulk,
                    "used_seq": res.used_seq,
                }))
            }
            "bounded_browser_tool_timeline" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                let omitted = payload.get("omitted");
                let budget_bytes =
                    usize_or(payload, "budget_bytes", SWARM_TOOL_TIMELINE_JSON_BYTES);
                let (calls, omitted_out) =
                    bounded_browser_tool_timeline(value, omitted, budget_bytes);
                Ok(json!({"calls": calls, "omitted": omitted_out}))
            }
            "swarm_snapshot_for_browser" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                let (snap, changed) = swarm_snapshot_for_browser(value);
                Ok(json!({"value": snap, "changed": changed}))
            }
            "count_file_writes" => {
                let tool_log = val_slice(payload, "tool_log");
                Ok(json!(count_file_writes(&tool_log)))
            }
            "snapshot_tool_timeline" => {
                let tool_log = val_slice(payload, "tool_log");
                let (names, calls, omitted) = snapshot_tool_timeline(&tool_log);
                Ok(json!({"names": names, "calls": calls, "omitted": omitted}))
            }
            "safe_flow_image_uri" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(safe_flow_image_uri(value)))
            }
            "sanitize_flow_public_value" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                let depth = usize_or(payload, "depth", 0);
                let field_name = str_or(payload, "field_name", "");
                Ok(sanitize_flow_public_value(value, depth, field_name))
            }
            "flow_canonical_public_round" => {
                let round_entry = payload.get("round_entry").unwrap_or(&Value::Null);
                let agent_id = str_or(payload, "agent_id", "");
                let tool_call_id = str_or(payload, "tool_call_id", "");
                let tool_args = payload.get("tool_args").unwrap_or(&Value::Null);
                let tool_content = payload.get("tool_content").unwrap_or(&Value::Null);
                let task_id = str_or(payload, "task_id", "");
                Ok(flow_canonical_public_round(
                    round_entry,
                    agent_id,
                    tool_call_id,
                    tool_args,
                    tool_content,
                    task_id,
                ))
            }
            "flow_structured_result_meta" => {
                let fn_name = str_or(payload, "fn_name", "");
                let results = payload.get("results").unwrap_or(&Value::Null);
                Ok(flow_structured_result_meta(fn_name, results))
            }
            other => Err(format!("unknown presentation action: {other}")),
        }
    }

    fn dispatch_result_format(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "constants" => Ok(json!({
                "MAX_COMPRESSED_RESULT_CHARS": MAX_COMPRESSED_RESULT_CHARS,
            })),
            "format_commas" => {
                let n = i64_or(payload, "n", 0);
                Ok(json!(format_commas(n)))
            }
            "compress_result" => {
                let text = opt_str(payload, "text");
                let max_chars = usize_or(payload, "max_chars", MAX_COMPRESSED_RESULT_CHARS);
                let role = str_or(payload, "role", "");
                Ok(json!(compress_result(text, max_chars, role)))
            }
            "format_sub_results_for_master" => {
                let results: Vec<MasterFormatItem> = serde_json::from_value(
                    payload.get("results").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("invalid results: {e}"))?;
                let max_chars =
                    usize_or(payload, "max_chars_per_result", MAX_COMPRESSED_RESULT_CHARS);
                Ok(json!(format_sub_results_for_master(&results, max_chars)))
            }
            "validate_subtask_spec_dict" => {
                let d = map_field(payload, "spec");
                match validate_subtask_spec_dict(&d) {
                    Ok(cleaned) => Ok(json!({"ok": true, "spec": Value::Object(cleaned)})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "swarm_event_to_dict" => {
                let ev = map_field(payload, "event");
                Ok(swarm_event_to_dict(&ev))
            }
            "swarm_event_to_legacy_fields" => {
                let ev = map_field(payload, "event");
                Ok(swarm_event_to_legacy_fields(&ev))
            }
            other => Err(format!("unknown result_format action: {other}")),
        }
    }

    fn dispatch_registry(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "constants" => Ok(json!({
                "SPAWN_AGENTS_NAME": SPAWN_AGENTS_NAME,
                "CATALOGUE_EXCLUDED_ROLES": CATALOGUE_EXCLUDED_ROLES,
                "SUB_AGENT_DENYLIST": SUB_AGENT_DENYLIST,
                "READ_ONLY_AGENT_EXTRA_BAN": READ_ONLY_AGENT_EXTRA_BAN,
            })),
            "agent_roles" => {
                let vu = str_or(payload, "vu_role_prompt", "");
                Ok(Value::Object(agent_roles(vu)))
            }
            "resolve_spawnable_role" => {
                let name = opt_str(payload, "name");
                let roles = if let Some(obj) = payload.get("roles").and_then(Value::as_object) {
                    obj.clone()
                } else {
                    agent_roles("")
                };
                Ok(json!(resolve_spawnable_role(name, &roles)))
            }
            "format_role_catalogue" => {
                let roles = if let Some(obj) = payload.get("roles").and_then(Value::as_object) {
                    obj.clone()
                } else {
                    agent_roles("")
                };
                let artifact_names = str_vec(payload, "artifact_names");
                let denylist = str_vec(payload, "denylist");
                let team_msg_names = str_vec(payload, "team_msg_names");
                Ok(json!(format_role_catalogue(
                    &roles,
                    &artifact_names,
                    &denylist,
                    &team_msg_names
                )))
            }
            "artifact_tool_schemas" => Ok(Value::Array(artifact_tool_schemas())),
            "build_spawn_agents_description" => {
                let role_catalogue = str_or(payload, "role_catalogue", "");
                let denylist = str_vec(payload, "denylist");
                let poll_wait_cap_s = i64_or(payload, "poll_wait_cap_s", 300);
                Ok(json!(build_spawn_agents_description(
                    role_catalogue,
                    &denylist,
                    poll_wait_cap_s
                )))
            }
            "build_control_tool_schemas" => {
                let spawn_description = str_or(payload, "spawn_description", "");
                Ok(build_control_tool_schemas(spawn_description))
            }
            "scope_tools_for_role" => {
                let hints = str_vec(payload, "hints");
                let all_tools = val_slice(payload, "all_tools");
                let denylist = str_vec(payload, "denylist");
                let team_msg_names = str_vec(payload, "team_msg_names");
                let message_contract = payload.get("message_contract").unwrap_or(&Value::Null);
                let out = scope_tools_for_role(
                    &hints,
                    &all_tools,
                    &denylist,
                    &team_msg_names,
                    message_contract,
                )?;
                Ok(Value::Array(out))
            }
            "filter_scoped_tools_for_spec" => {
                let scoped = val_slice(payload, "scoped");
                let spec_tools = str_vec(payload, "spec_tools");
                let mut renamed: HashMap<String, String> = HashMap::new();
                if let Some(obj) = payload.get("renamed_tool_names").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            renamed.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                let bg = str_vec(payload, "background_tool_names");
                Ok(Value::Array(filter_scoped_tools_for_spec(
                    &scoped,
                    &spec_tools,
                    &renamed,
                    &bg,
                )))
            }
            "resolve_multi_agent_backend" => {
                let requested = str_or(payload, "requested", "auto");
                let protocol = str_or(payload, "protocol", "");
                let profile = str_or(payload, "profile", "");
                let oauth = str_or(payload, "oauth", "");
                let local_swarm_available = bool_or(payload, "local_swarm_available", true);
                let has_inference_profile = bool_or(payload, "has_inference_profile", false);
                let route_feature_responses_multi_agent =
                    bool_or(payload, "route_feature_responses_multi_agent", false);
                let is_official_gpt56 = bool_or(payload, "is_official_gpt56", false);
                Ok(json!(resolve_multi_agent_backend(
                    requested,
                    protocol,
                    profile,
                    oauth,
                    local_swarm_available,
                    has_inference_profile,
                    route_feature_responses_multi_agent,
                    is_official_gpt56,
                )))
            }
            "project_multi_agent_wire_tools" => {
                let tools = val_slice(payload, "tools");
                let authority_catalog = val_slice(payload, "authority_catalog");
                let backend = str_or(payload, "backend", "");
                Ok(Value::Array(project_multi_agent_wire_tools(
                    &tools,
                    &authority_catalog,
                    backend,
                )))
            }
            "filter_read_only_swarm_tools" => {
                let tools = val_slice(payload, "tools");
                let banned = str_vec(payload, "banned_names");
                Ok(Value::Array(filter_read_only_swarm_tools(&tools, &banned)))
            }
            "catalog_has_spawn_agents" => {
                let catalog = val_slice(payload, "catalog");
                Ok(json!(catalog_has_spawn_agents(&catalog)))
            }
            other => Err(format!("unknown registry action: {other}")),
        }
    }

    fn dispatch_snapshot(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "unwrap_result_payload" => {
                let v = payload.get("payload").unwrap_or(&Value::Null);
                Ok(unwrap_result_payload(v))
            }
            "round_handle" => {
                let entry = payload.get("round_entry").unwrap_or(&Value::Null);
                let fb = payload.get("fallback_observation");
                Ok(Value::Object(round_handle(entry, fb)))
            }
            "run_id" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(run_id(v)))
            }
            "round_handle_ids" => {
                let entry = payload.get("round_entry").unwrap_or(&Value::Null);
                let fb = payload.get("fallback_observation");
                Ok(json!(round_handle_ids(entry, fb)))
            }
            "matching_snapshot_ids" => {
                let entry = payload.get("round_entry").unwrap_or(&Value::Null);
                let snap = payload.get("snapshot").unwrap_or(&Value::Null);
                let fb = payload.get("fallback_observation");
                Ok(json!(matching_snapshot_ids(entry, snap, fb)))
            }
            "snapshot_version" => {
                let snap = payload.get("snap").unwrap_or(&Value::Null);
                Ok(json!(snapshot_version(snap)))
            }
            "filter_snapshot" => {
                let snap = payload.get("snapshot").unwrap_or(&Value::Null);
                let keep_ids = str_set(payload, "keep_ids");
                Ok(filter_snapshot(snap, &keep_ids))
            }
            "stamp_round" => {
                let entry = payload.get("round_entry").unwrap_or(&Value::Null);
                let snap = payload.get("snapshot").unwrap_or(&Value::Null);
                let fb = payload.get("fallback_observation");
                let (out, changed) = stamp_round(entry, snap, fb);
                Ok(json!({"round_entry": out, "changed": changed}))
            }
            "checkpoint_outcome" => {
                let cp = payload.get("checkpoint").unwrap_or(&Value::Null);
                Ok(json!(checkpoint_outcome(cp)))
            }
            "result_output_fields" => {
                let status = str_or(payload, "status", "");
                let error_message = str_or(payload, "error_message", "");
                let final_answer = str_or(payload, "final_answer", "");
                let contract_error = str_or(payload, "contract_error", "");
                let answer_key = str_or(payload, "answer_key", "answer");
                Ok(result_output_fields(
                    status,
                    error_message,
                    final_answer,
                    contract_error,
                    answer_key,
                ))
            }
            "last_assistant_text" => {
                let messages = val_slice(payload, "messages");
                Ok(json!(last_assistant_text(&messages)))
            }
            "unsettled_status" => {
                let agent_id = str_or(payload, "agent_id", "");
                let started_ids = str_set(payload, "started_ids");
                let terminated = bool_or(payload, "terminated", false);
                let restart_suspended = bool_or(payload, "restart_suspended", false);
                let aborted = bool_or(payload, "aborted", false);
                let stalled_ids = str_set(payload, "stalled_ids");
                Ok(json!(unsettled_status(
                    agent_id,
                    &started_ids,
                    terminated,
                    restart_suspended,
                    aborted,
                    &stalled_ids,
                )))
            }
            "pending_status_fields" => {
                let depends_on = str_vec(payload, "depends_on");
                let status = str_or(payload, "status", "");
                let result_ids = str_set(payload, "result_ids");
                Ok(pending_status_fields(&depends_on, status, &result_ids))
            }
            "compute_driver_outcome" => {
                let spec_ids = str_vec(payload, "spec_ids");
                let mut result_statuses = HashMap::new();
                if let Some(obj) = payload.get("result_statuses").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            result_statuses.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                let stalled_ids = str_set(payload, "stalled_ids");
                let total_results = usize_or(payload, "total_results", 0);
                let failed_results = usize_or(payload, "failed_results", 0);
                let total_tokens = i64_or(payload, "total_tokens", 0);
                let driver_error = opt_str(payload, "driver_error");
                let stop_stalled = bool_or(payload, "stop_stalled", false);
                let aborted = bool_or(payload, "aborted", false);
                let restart_suspended = bool_or(payload, "restart_suspended", false);
                Ok(compute_driver_outcome(
                    &spec_ids,
                    &result_statuses,
                    &stalled_ids,
                    total_results,
                    failed_results,
                    total_tokens,
                    driver_error,
                    stop_stalled,
                    aborted,
                    restart_suspended,
                ))
            }
            "agent_status_counts" => {
                let agents = val_slice(payload, "agents");
                Ok(agent_status_counts(&agents))
            }
            "project_persisted_swarm_status" => {
                let row = payload.get("row").unwrap_or(&Value::Null);
                let task_id = str_or(payload, "task_id", "");
                let key = str_or(payload, "key", "");
                let interrupted = bool_or(payload, "interrupted", false);
                Ok(project_persisted_swarm_status(
                    row,
                    task_id,
                    key,
                    interrupted,
                ))
            }
            "project_recorded_run_status" => {
                let mut records: Vec<(String, Value)> = Vec::new();
                if let Some(arr) = payload.get("records").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(pair) = item.as_array() {
                            if pair.len() >= 2 {
                                let k = pair[0].as_str().unwrap_or("").to_owned();
                                records.push((k, pair[1].clone()));
                            }
                        }
                    }
                }
                let task_id = str_or(payload, "task_id", "");
                let resolved_key = str_or(payload, "resolved_key", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                Ok(
                    project_recorded_run_status(&records, task_id, resolved_key, swarm_run_id)
                        .unwrap_or(Value::Null),
                )
            }
            "build_await_response" => {
                let roster = val_slice(payload, "roster");
                let completed_payloads_in = val_slice(payload, "completed_payloads");
                let completed_ids = str_vec(payload, "completed_ids");
                let still_running = str_vec(payload, "still_running");
                let unknown_in = str_vec(payload, "unknown");
                let mode = str_or(payload, "mode", "all");
                let timed_out = bool_or(payload, "timed_out", false);
                let note_in = str_or(payload, "note", "");
                let awaited_ids_vec: Option<Vec<String>> = payload
                    .get("awaited_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    });
                let poll_wait_cap_s = i64_or(payload, "poll_wait_cap_s", 300);
                Ok(build_await_response(
                    &roster,
                    completed_payloads_in,
                    &completed_ids,
                    &still_running,
                    &unknown_in,
                    mode,
                    timed_out,
                    note_in,
                    awaited_ids_vec.as_deref(),
                    poll_wait_cap_s,
                ))
            }
            "build_agent_snapshot" => {
                let specs = val_slice(payload, "specs");
                let results_by_id = map_field(payload, "results_by_id");
                let live_agents = map_field(payload, "live_agents");
                let started_at_ms = map_field(payload, "started_at_ms");
                let stalled_agents = map_field(payload, "stalled_agents");
                let terminated = bool_or(payload, "terminated", false);
                let restart_suspended = bool_or(payload, "restart_suspended", false);
                let aborted = bool_or(payload, "aborted", false);
                let task_id = str_or(payload, "task_id", "");
                Ok(build_agent_snapshot(
                    &specs,
                    &results_by_id,
                    &live_agents,
                    &started_at_ms,
                    &stalled_agents,
                    terminated,
                    restart_suspended,
                    aborted,
                    task_id,
                ))
            }
            "build_master_status" => {
                let specs = val_slice(payload, "specs");
                let results_by_id = map_field(payload, "results_by_id");
                let live_agents = map_field(payload, "live_agents");
                let started_at_ms = map_field(payload, "started_at_ms");
                let stalled_ids = str_set(payload, "stalled_ids");
                let terminated = bool_or(payload, "terminated", false);
                let restart_suspended = bool_or(payload, "restart_suspended", false);
                let aborted = bool_or(payload, "aborted", false);
                let include_tool_timeline = bool_or(payload, "include_tool_timeline", false);
                let cap = usize_or(payload, "cap", SWARM_TOOL_TIMELINE_ROW_LIMIT);
                Ok(build_master_status(
                    &specs,
                    &results_by_id,
                    &live_agents,
                    &started_at_ms,
                    &stalled_ids,
                    terminated,
                    restart_suspended,
                    aborted,
                    include_tool_timeline,
                    cap,
                ))
            }
            "build_agent_complete_event" => {
                let spec = payload.get("spec").unwrap_or(&Value::Null);
                let result = payload.get("result").unwrap_or(&Value::Null);
                let model = str_or(payload, "model", "");
                let terminal_status = str_or(payload, "terminal_status", "");
                Ok(build_agent_complete_event(
                    spec,
                    result,
                    model,
                    terminal_status,
                ))
            }
            "build_get_agent_result_response" => {
                let agent_id = str_or(payload, "agent_id", "");
                let found_entry = payload.get("found_entry").filter(|v| !v.is_null());
                let is_running = bool_or(payload, "is_running", false);
                let is_pending = bool_or(payload, "is_pending", false);
                let poll_wait_cap_s = i64_or(payload, "poll_wait_cap_s", 300);
                Ok(build_get_agent_result_response(
                    agent_id,
                    found_entry,
                    is_running,
                    is_pending,
                    poll_wait_cap_s,
                ))
            }
            "plan_await_state" => {
                let ids: Option<Vec<String>> =
                    payload.get("ids").and_then(Value::as_array).map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    });
                let mode = str_or(payload, "mode", "any");
                let known_ids = str_set(payload, "known_ids");
                let done_ids = str_set(payload, "done_ids");
                let delivered_ids = str_set(payload, "delivered_ids");
                Ok(plan_await_state(
                    ids.as_deref(),
                    mode,
                    &known_ids,
                    &done_ids,
                    &delivered_ids,
                ))
            }
            "build_await_nothing_to_wait_note" => {
                let completed_count = usize_or(payload, "completed_count", 0);
                let has_ids = bool_or(payload, "has_ids", false);
                let has_done = bool_or(payload, "has_done", false);
                let unknown = str_vec(payload, "unknown");
                Ok(json!(build_await_nothing_to_wait_note(
                    completed_count,
                    has_ids,
                    has_done,
                    &unknown,
                )))
            }
            "build_await_terminated_note" => {
                let completed_count = usize_or(payload, "completed_count", 0);
                let still_running = str_vec(payload, "still_running");
                Ok(json!(build_await_terminated_note(
                    completed_count,
                    &still_running,
                )))
            }
            "build_await_timeout_diagnosis" => {
                let states = val_slice(payload, "still_running_states");
                Ok(build_await_timeout_diagnosis(&states))
            }
            "plan_rehydrate_agents" => {
                let specs = val_slice(payload, "specs");
                let persisted_agents = val_slice(payload, "persisted_agents");
                let resume_parent_stop = bool_or(payload, "resume_parent_stop", false);
                let surviving_errors = map_field(payload, "surviving_errors");
                Ok(plan_rehydrate_agents(
                    &specs,
                    &persisted_agents,
                    resume_parent_stop,
                    &surviving_errors,
                ))
            }
            "build_resident_swarm_status" => {
                let task_id = str_or(payload, "task_id", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                let status_map = map_field(payload, "status_map");
                let is_terminated = bool_or(payload, "is_terminated", false);
                let is_restart_suspended = bool_or(payload, "is_restart_suspended", false);
                let is_draining_handoff = bool_or(payload, "is_draining_handoff", false);
                let created_at = payload.get("created_at").unwrap_or(&Value::Null);
                Ok(build_resident_swarm_status(
                    task_id,
                    swarm_run_id,
                    &status_map,
                    is_terminated,
                    is_restart_suspended,
                    is_draining_handoff,
                    created_at,
                ))
            }
            "build_await_from_disk_response" => {
                let ids_in = str_vec(payload, "ids_in");
                let recovered_by_id = map_field(payload, "recovered_by_id");
                let mode = str_or(payload, "mode", "any");
                Ok(
                    build_await_from_disk_response(&ids_in, &recovered_by_id, mode)
                        .unwrap_or(Value::Null),
                )
            }
            other => Err(format!("unknown snapshot action: {other}")),
        }
    }

    fn dispatch_artifact_store(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "create" => {
                let max_total_chars = usize_or(payload, "max_total_chars", 500_000);
                let max_age_seconds = f64_or(payload, "max_age_seconds", 3600.0);
                let id = self.alloc_handle();
                self.artifact_stores.insert(
                    id,
                    ArtifactStoreEngine::new(max_total_chars, max_age_seconds),
                );
                Ok(json!({"handle": id}))
            }
            "drop" => {
                let id = u64_field(payload, "handle")?;
                self.artifact_stores.remove(&id);
                Ok(json!({"ok": true}))
            }
            "put" => {
                let id = u64_field(payload, "handle")?;
                let key = req_str(payload, "key")?.to_owned();
                let content = req_str(payload, "content")?.to_owned();
                let writer = str_or(payload, "writer", "").to_owned();
                let tags = str_vec(payload, "tags");
                let now = f64_or(payload, "now", 0.0);
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                store.put(key, content, writer, tags, now);
                Ok(json!({"ok": true}))
            }
            "get" => {
                let id = u64_field(payload, "handle")?;
                let key = req_str(payload, "key")?;
                let now = f64_or(payload, "now", 0.0);
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                Ok(json!(store.get(key, now)))
            }
            "list_keys" => {
                let id = u64_field(payload, "handle")?;
                let tag = opt_str(payload, "tag");
                let now = f64_or(payload, "now", 0.0);
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                Ok(json!(store.list_keys(tag, now)))
            }
            "summary" => {
                let id = u64_field(payload, "handle")?;
                let max_preview = usize_or(payload, "max_preview", 100);
                let now = f64_or(payload, "now", 0.0);
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                Ok(json!(store.summary(max_preview, now)))
            }
            "clear" => {
                let id = u64_field(payload, "handle")?;
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                store.clear();
                Ok(json!({"ok": true}))
            }
            "stats" => {
                let id = u64_field(payload, "handle")?;
                let store = self
                    .artifact_stores
                    .get(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                Ok(store.stats())
            }
            "evict_expired" => {
                let id = u64_field(payload, "handle")?;
                let now = f64_or(payload, "now", 0.0);
                let store = self
                    .artifact_stores
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown artifact_store handle {id}"))?;
                Ok(json!(store.evict_expired(now)))
            }
            "format_artifact_summary" => {
                let max_preview = usize_or(payload, "max_preview", 100);
                let mut items: Vec<(String, ArtifactEntry)> = Vec::new();
                if let Some(arr) = payload.get("items").and_then(Value::as_array) {
                    for pair in arr {
                        if let Some(p) = pair.as_array() {
                            if p.len() >= 2 {
                                let k = p[0].as_str().unwrap_or("").to_owned();
                                let entry: ArtifactEntry = serde_json::from_value(p[1].clone())
                                    .map_err(|e| format!("invalid artifact entry: {e}"))?;
                                items.push((k, entry));
                            }
                        }
                    }
                }
                Ok(json!(format_artifact_summary(&items, max_preview)))
            }
            other => Err(format!("unknown artifact_store action: {other}")),
        }
    }

    fn dispatch_messages(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "validate_message" => {
                let content = payload.get("content").unwrap_or(&Value::Null);
                let kind = payload.get("kind").unwrap_or(&Value::Null);
                let key = payload.get("key").unwrap_or(&Value::Null);
                let limits = parse_limits(payload)?;
                match validate_message(content, kind, key, &limits) {
                    Ok(()) => Ok(json!({"ok": true})),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "message_error",
                        "code": e.code,
                        "message": e.message,
                        "submission_state": e.submission_state,
                        "category": e.category,
                    })),
                }
            }
            "uuid5_url" => Ok(json!(uuid5_url(req_str(payload, "name")?))),
            "team_message_key" => {
                let agent_id = str_or(payload, "agent_id", "");
                let key = str_or(payload, "key", "");
                Ok(json!(team_message_key(agent_id, key)))
            }
            "team_guidance" => {
                let agent_id = str_or(payload, "agent_id", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                Ok(json!(team_guidance(agent_id, swarm_run_id)))
            }
            "html_escape" => Ok(json!(html_escape(str_or(payload, "text", "")))),
            "render_agent_message_xml" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                Ok(json!(render_agent_message_xml(item)))
            }
            "mailbox_key" => {
                let owner = i64_or(payload, "owner", 0);
                let tenant = str_or(payload, "tenant", "");
                let conversation_id = str_or(payload, "conversation_id", "");
                let run_id = str_or(payload, "run_id", "");
                let agent_id = str_or(payload, "agent_id", "");
                Ok(json!(mailbox_key(
                    owner,
                    tenant,
                    conversation_id,
                    run_id,
                    agent_id
                )))
            }
            "decode_mailbox" => {
                let row = payload.get("row").filter(|v| !v.is_null());
                let expected_binding = payload.get("expected_binding").unwrap_or(&Value::Null);
                let limits = parse_limits(payload)?;
                match decode_mailbox(row, expected_binding, &limits) {
                    Ok((value, version)) => {
                        Ok(json!({"ok": true, "value": value, "version": version}))
                    }
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "mailbox_transition" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let transition = req_str(payload, "transition")?;
                let ids = str_vec(payload, "ids");
                let child_task_id = str_or(payload, "child_task_id", "");
                let round_num = i64_or(payload, "round_num", 0);
                let now_ms = i64_or(payload, "now_ms", 0);
                Ok(mailbox_transition(
                    value,
                    transition,
                    &ids,
                    child_task_id,
                    round_num,
                    now_ms,
                ))
            }
            "receipt_fields" => {
                let binding = payload.get("binding").unwrap_or(&Value::Null);
                let item = payload.get("item").unwrap_or(&Value::Null);
                let limits = parse_limits(payload)?;
                match receipt_fields(binding, item, &limits) {
                    Ok(v) => Ok(json!({"ok": true, "fields": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "receipts_next_ticket" => Ok(json!({"ticket": self.resident_receipts.next_ticket()})),
            "receipts_create_session" => {
                Ok(json!({"session_id": self.resident_receipts.create_session()}))
            }
            "receipts_drop_session" => {
                let id = u64_field(payload, "session_id")?;
                self.resident_receipts.drop_session(id);
                Ok(json!({"ok": true}))
            }
            "receipts_observe_row" => {
                let id = u64_field(payload, "session_id")?;
                let key = req_str(payload, "key")?.to_owned();
                let revision = i64_or(payload, "revision", 0);
                let row = payload.get("row").cloned().unwrap_or(Value::Null);
                let ticket = u64_field(payload, "ticket")?;
                self.resident_receipts
                    .observe_row(id, key, revision, row, ticket);
                Ok(json!({"ok": true}))
            }
            "receipts_forget_row" => {
                let id = u64_field(payload, "session_id")?;
                let key = req_str(payload, "key")?;
                self.resident_receipts.forget_row(id, key);
                Ok(json!({"ok": true}))
            }
            "receipts_observe_scope" => {
                let id = u64_field(payload, "session_id")?;
                let scope_key = req_str(payload, "scope_key")?.to_owned();
                let refusal = payload
                    .get("refusal")
                    .and_then(Value::as_array)
                    .and_then(|a| {
                        if a.len() >= 2 {
                            Some((
                                a[0].as_str().unwrap_or("").to_owned(),
                                a[1].as_str().unwrap_or("").to_owned(),
                            ))
                        } else {
                            None
                        }
                    });
                let ticket = u64_field(payload, "ticket")?;
                self.resident_receipts
                    .observe_scope(id, scope_key, refusal, ticket);
                Ok(json!({"ok": true}))
            }
            "receipts_snapshot_view" => {
                let id = u64_field(payload, "session_id")?;
                Ok(self.resident_receipts.snapshot_view(id))
            }
            "receipts_create_failure_log" => Ok(json!({
                "log_id": self.resident_receipts.create_failure_log()
            })),
            "receipts_drop_failure_log" => {
                let log_id = u64_field(payload, "log_id")?;
                self.resident_receipts.drop_failure_log(log_id);
                Ok(json!({"ok": true}))
            }
            "receipts_failure_log_keys" => {
                let log_id = u64_field(payload, "log_id")?;
                Ok(json!(self.resident_receipts.failure_log_keys(log_id)))
            }
            "receipts_report_failure" => {
                let log_id = payload.get("log_id").and_then(Value::as_u64).unwrap_or(0);
                let run_id = str_or(payload, "run_id", "");
                let now = f64_or(payload, "now", 0.0);
                let interval_s = f64_or(payload, "interval_s", 300.0);
                let max_runs = usize_or(payload, "max_runs", 256);
                Ok(json!(self.resident_receipts.report_snapshot_failure(
                    log_id, run_id, now, interval_s, max_runs
                )))
            }
            "receipts_report_success" => {
                let log_id = payload.get("log_id").and_then(Value::as_u64).unwrap_or(0);
                let run_id = str_or(payload, "run_id", "");
                let now = f64_or(payload, "now", 0.0);
                let interval_s = f64_or(payload, "interval_s", 300.0);
                Ok(json!(self
                    .resident_receipts
                    .report_snapshot_success(log_id, run_id, now, interval_s)))
            }
            "validate_message_service_args" => {
                let args = payload.get("args").unwrap_or(&Value::Null);
                let sending = bool_or(payload, "sending", false);
                match validate_message_service_args(args, sending) {
                    Ok((agent_id, run_id)) => {
                        Ok(json!({"ok": true, "agent_id": agent_id, "run_id": run_id}))
                    }
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "message_error",
                        "code": e.code,
                        "message": e.message,
                        "submission_state": e.submission_state,
                        "category": e.category,
                    })),
                }
            }
            "format_message_service_read" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let agent_id = str_or(payload, "agent_id", "");
                let run_id = str_or(payload, "run_id", "");
                let ended = bool_or(payload, "ended", false);
                let message_id = payload.get("message_id").filter(|v| !v.is_null());
                match format_message_service_read(value, agent_id, run_id, ended, message_id) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "message_error",
                        "code": e.code,
                        "message": e.message,
                        "submission_state": e.submission_state,
                        "category": e.category,
                    })),
                }
            }
            "classify_launch" => {
                let reply = opt_str(payload, "reply");
                let run_id = str_or(payload, "run_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let conversation_id = str_or(payload, "conversation_id", "");
                Ok(classify_launch(reply, run_id, swarm_key, conversation_id))
            }
            "launch_lookup" => {
                let run_id = str_or(payload, "run_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let session_id = str_or(payload, "session_id", "");
                let handle = payload.get("handle").filter(|v| !v.is_null());
                Ok(launch_lookup(run_id, swarm_key, session_id, handle))
            }
            "apply_launch_outcome" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let run_id = str_or(payload, "run_id", "");
                let generation = i64_or(payload, "generation", 0);
                let outcome_state = str_or(payload, "outcome_state", "");
                let outcome_handle = payload.get("outcome_handle").unwrap_or(&Value::Null);
                Ok(apply_launch_outcome(
                    value,
                    run_id,
                    generation,
                    outcome_state,
                    outcome_handle,
                ))
            }
            "retained_scope_for" => {
                let normalized_project_path = str_or(payload, "normalized_project_path", "");
                let conversation_id = str_or(payload, "conversation_id", "");
                let requested = str_or(payload, "requested", "");
                match retained_scope_for(normalized_project_path, conversation_id, requested) {
                    Ok(s) => Ok(json!({"ok": true, "scope": s})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_prefix" => {
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                match retained_prefix(user_id, tenant_id, scope) {
                    Ok(s) => Ok(json!({"ok": true, "prefix": s})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_key" => {
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                let agent_id = str_or(payload, "agent_id", "");
                match retained_key(user_id, tenant_id, scope, agent_id) {
                    Ok(s) => Ok(json!({"ok": true, "key": s})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_roster_value" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                let source_version = i64_or(payload, "source_version", 0);
                Ok(retained_roster_value(value, source_version))
            }
            "retained_public_view" => {
                let value = payload.get("value").unwrap_or(&Value::Null);
                let memory = bool_or(payload, "memory", false);
                Ok(retained_public_view(value, memory))
            }
            "check_retained_owned_session" => {
                let session = payload.get("session").unwrap_or(&Value::Null);
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                let retained_agent_id = str_or(payload, "retained_agent_id", "");
                let child_agent_id = str_or(payload, "child_agent_id", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                let conversation_id = str_or(payload, "conversation_id", "");
                Ok(check_retained_owned_session(
                    session,
                    user_id,
                    tenant_id,
                    scope,
                    retained_agent_id,
                    child_agent_id,
                    swarm_run_id,
                    conversation_id,
                )
                .unwrap_or(Value::Null))
            }
            "validate_retained_message_args" => {
                let args = payload.get("args").unwrap_or(&Value::Null);
                let sending = bool_or(payload, "sending", false);
                let is_worker = bool_or(payload, "is_worker", false);
                match validate_retained_message_args(args, sending, is_worker) {
                    Ok((agent_id, run_id, scope, extra)) => Ok(json!({
                        "ok": true,
                        "agent_id": agent_id,
                        "run_id": run_id,
                        "scope": scope,
                        "extra": extra,
                    })),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error_kind": "message_error",
                        "code": e.code,
                        "message": e.message,
                        "submission_state": e.submission_state,
                        "category": e.category,
                    })),
                }
            }
            "build_retained_receipt" => {
                let agent_id = str_or(payload, "agent_id", "");
                let scope = str_or(payload, "scope", "");
                let operation = payload.get("operation").unwrap_or(&Value::Null);
                let state = str_or(payload, "state", "");
                let launch = payload.get("launch").filter(|v| !v.is_null());
                let mailbox = payload.get("mailbox").filter(|v| !v.is_null());
                Ok(build_retained_receipt(
                    agent_id, scope, operation, state, launch, mailbox,
                ))
            }
            "idle_coordinator_action" => {
                let controls = str_vec(payload, "controls");
                Ok(json!(idle_coordinator_action(&controls)))
            }
            "message_recovery_action" => {
                let fn_name = str_or(payload, "fn_name", "");
                let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
                let is_worker = bool_or(payload, "is_worker", false);
                let code = str_or(payload, "code", "");
                let submission_state = str_or(payload, "submission_state", "");
                let controls = str_vec(payload, "controls");
                Ok(json!(message_recovery_action(
                    fn_name,
                    fn_args,
                    is_worker,
                    code,
                    submission_state,
                    &controls,
                )))
            }
            "retained_finish_assignment" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let run_id = str_or(payload, "run_id", "");
                let messages = val_slice(payload, "messages");
                let result = payload.get("result").unwrap_or(&Value::Null);
                match retained_finish_assignment(value, run_id, &messages, result) {
                    Ok(v) => Ok(json!({"ok": true, "value": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_validate_promote" => {
                let session = payload.get("session").filter(|v| !v.is_null());
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let source_id = str_or(payload, "source_id", "");
                match retained_validate_promote(session, user_id, tenant_id, source_id) {
                    Ok(v) => Ok(json!({"ok": true, "data": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_transition" => {
                let current = payload.get("current").cloned().unwrap_or(Value::Null);
                let act = str_or(payload, "transition", "");
                let abandon = bool_or(payload, "abandon", false);
                let run_id = str_or(payload, "run_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let conv_id = str_or(payload, "conv_id", "");
                match retained_transition(current, act, abandon, run_id, swarm_key, conv_id) {
                    Ok(v) => Ok(json!({"ok": true, "value": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_validate_assign_args" => {
                let args = payload.get("args").unwrap_or(&Value::Null);
                match retained_validate_assign_args(args) {
                    Ok(v) => Ok(json!({"ok": true, "args": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_format_assign_response" => {
                let outcome_state = str_or(payload, "outcome_state", "");
                let outcome_handle = payload.get("outcome_handle").unwrap_or(&Value::Null);
                let agent_id = str_or(payload, "agent_id", "");
                let agent_name = str_or(payload, "agent_name", "");
                let run_id = str_or(payload, "run_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                Ok(retained_format_assign_response(
                    outcome_state,
                    outcome_handle,
                    agent_id,
                    agent_name,
                    run_id,
                    swarm_key,
                ))
            }
            "retained_msg_resolve_witness" => {
                let current = payload.get("current").unwrap_or(&Value::Null);
                let operation = payload.get("operation").unwrap_or(&Value::Null);
                Ok(retained_msg_resolve_witness(current, operation))
            }
            "retained_msg_save_outcome" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let op_key = str_or(payload, "op_key", "");
                let outcome = payload.get("outcome").unwrap_or(&Value::Null);
                let release = bool_or(payload, "release", false);
                Ok(retained_msg_save_outcome(value, op_key, outcome, release))
            }
            "retained_msg_reserve" => {
                let current = payload.get("current").cloned().unwrap_or(Value::Null);
                let op_key = str_or(payload, "op_key", "");
                let request = payload.get("request").unwrap_or(&Value::Null);
                let claim_id = str_or(payload, "claim_id", "");
                let run_id = str_or(payload, "run_id", "");
                let session_id = str_or(payload, "session_id", "");
                let conv_id = str_or(payload, "conv_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let scope = str_or(payload, "scope", "");
                let agent_id = str_or(payload, "agent_id", "");
                let owned_session = payload.get("owned_session").filter(|v| !v.is_null());
                let has_checked_session = bool_or(payload, "has_checked_session", false);
                Ok(retained_msg_reserve(
                    current,
                    op_key,
                    request,
                    claim_id,
                    run_id,
                    session_id,
                    conv_id,
                    swarm_key,
                    scope,
                    agent_id,
                    owned_session,
                    has_checked_session,
                ))
            }
            "retained_msg_compact_launch" => {
                let handle = payload.get("handle").unwrap_or(&Value::Null);
                let child_agent_id = str_or(payload, "child_agent_id", "");
                Ok(retained_msg_compact_launch(handle, child_agent_id))
            }
            "retained_validate_record" => {
                let row = payload.get("row").unwrap_or(&Value::Null);
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                let agent_id = str_or(payload, "agent_id", "");
                match retained_validate_record(row, user_id, tenant_id, scope, agent_id) {
                    Ok(v) => Ok(json!({"ok": true, "data": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_validate_list_page" => {
                let rows = payload.get("rows").unwrap_or(&Value::Null);
                let prefix = str_or(payload, "prefix", "");
                let after = str_or(payload, "after", "").to_owned();
                let page_limit = usize_or(payload, "page_limit", 1000);
                match retained_validate_list_page(rows, prefix, after, page_limit) {
                    Ok(next_after) => Ok(json!({"ok": true, "after": next_after})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_validate_index_row" => {
                let row = payload.get("row").unwrap_or(&Value::Null);
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                match retained_validate_index_row(row, user_id, tenant_id, scope) {
                    Ok(v) => Ok(json!({"ok": true, "value": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "retained_build_new_record" => {
                let agent_id = str_or(payload, "agent_id", "");
                let user_id = i64_or(payload, "user_id", 0);
                let tenant_id = str_or(payload, "tenant_id", "");
                let scope = str_or(payload, "scope", "");
                let role = payload.get("role").unwrap_or(&Value::Null);
                let name = payload.get("name").unwrap_or(&Value::Null);
                let messages = val_slice(payload, "messages");
                let last_result = str_or(payload, "last_result", "");
                let last_status = str_or(payload, "last_status", "");
                let now_ms = i64_or(payload, "now_ms", 0);
                match retained_build_new_record(
                    agent_id,
                    user_id,
                    tenant_id,
                    scope,
                    role,
                    name,
                    &messages,
                    last_result,
                    last_status,
                    now_ms,
                ) {
                    Ok(v) => Ok(json!({"ok": true, "value": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "run_msg_validate_target_session" => {
                let row = payload.get("row").filter(|v| !v.is_null());
                let binding = payload.get("binding").unwrap_or(&Value::Null);
                let outcome_admitted = bool_or(payload, "outcome_admitted", false);
                Ok(run_msg_validate_target_session(
                    row,
                    binding,
                    outcome_admitted,
                ))
            }
            "run_msg_submit_transition" => {
                let value = payload.get("value").cloned().unwrap_or(Value::Null);
                let message_id = str_or(payload, "message_id", "");
                let kind = str_or(payload, "kind", "");
                let content = str_or(payload, "content", "");
                let sender_task_id = str_or(payload, "sender_task_id", "");
                let now_ms = i64_or(payload, "now_ms", 0);
                let limits = parse_limits(payload)?;
                Ok(run_msg_submit_transition(
                    value,
                    message_id,
                    kind,
                    content,
                    sender_task_id,
                    now_ms,
                    &limits,
                ))
            }
            "project_mailbox_receipts" => {
                let binding = payload.get("binding").unwrap_or(&Value::Null);
                let messages = val_slice(payload, "messages");
                let agent_id = str_or(payload, "agent_id", "");
                let label = str_or(payload, "label", "");
                let agent_status = opt_str(payload, "agent_status");
                let is_coordinator = bool_or(payload, "is_coordinator", false);
                let session_task_id = str_or(payload, "session_task_id", "");
                let child_task_id = opt_str(payload, "child_task_id");
                let limits = parse_limits(payload)?;
                match project_mailbox_receipts(
                    binding,
                    &messages,
                    agent_id,
                    label,
                    agent_status,
                    is_coordinator,
                    session_task_id,
                    child_task_id,
                    &limits,
                ) {
                    Ok(v) => Ok(json!({"ok": true, "data": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "msg_service_validate_uncreated_session" => {
                let row = payload.get("row").filter(|v| !v.is_null());
                let run_id = str_or(payload, "run_id", "");
                let conversation_id = str_or(payload, "conversation_id", "");
                let owner = i64_or(payload, "owner", 0);
                let tenant = str_or(payload, "tenant", "");
                let agent_id = str_or(payload, "agent_id", "");
                Ok(msg_service_validate_uncreated_session(
                    row,
                    run_id,
                    conversation_id,
                    owner,
                    tenant,
                    agent_id,
                ))
            }
            "msg_service_execution_ended" => {
                let execution = payload.get("execution").filter(|v| !v.is_null());
                let run_id = str_or(payload, "run_id", "");
                let agent_id = str_or(payload, "agent_id", "");
                Ok(json!(msg_service_execution_ended(
                    execution, run_id, agent_id
                )))
            }
            other => Err(format!("unknown messages action: {other}")),
        }
    }

    fn dispatch_recovery(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "checkpoint_recovery_error" => {
                let agent = payload.get("agent").unwrap_or(&Value::Null);
                Ok(json!(checkpoint_recovery_error(agent)))
            }
            "interrupted_tool_calls" => {
                let agent = payload.get("agent").unwrap_or(&Value::Null);
                Ok(Value::Array(interrupted_tool_calls(agent)))
            }
            "settle_interrupted_tool_round" => {
                let agent = payload.get("agent").unwrap_or(&Value::Null);
                Ok(settle_interrupted_tool_round(agent)
                    .map(Value::Array)
                    .unwrap_or(Value::Null))
            }
            "check_restart_source_attempt" => {
                let sess = payload.get("sess").unwrap_or(&Value::Null);
                let source = payload.get("source").unwrap_or(&Value::Null);
                let receipt = payload.get("receipt").unwrap_or(&Value::Null);
                let user_id = i64_or(payload, "user_id", 0);
                let allow_manual_stop = bool_or(payload, "allow_manual_stop", false);
                Ok(json!(check_restart_source_attempt(
                    sess,
                    source,
                    receipt,
                    user_id,
                    allow_manual_stop
                )))
            }
            "continuation_command_id" => {
                let mut specs: Vec<(String, bool)> = Vec::new();
                if let Some(arr) = payload.get("specs").and_then(Value::as_array) {
                    for pair in arr {
                        if let Some(p) = pair.as_array() {
                            if p.len() >= 2 {
                                specs.push((
                                    p[0].as_str().unwrap_or("").to_owned(),
                                    p[1].as_bool().unwrap_or(false),
                                ));
                            }
                        }
                    }
                }
                let source_id = str_or(payload, "source_id", "");
                Ok(json!(continuation_command_id(&specs, source_id)))
            }
            "durable_chain_allows" => {
                let turns = val_slice(payload, "turns");
                let command_id = str_or(payload, "command_id", "");
                let failure = bool_or(payload, "failure", false);
                let live_parent = opt_str(payload, "live_parent_turn_id");
                Ok(json!(durable_chain_allows(
                    &turns,
                    command_id,
                    failure,
                    live_parent
                )))
            }
            "build_autocontinue_input_projection" => {
                let statuses = str_vec(payload, "statuses");
                let command_id = str_or(payload, "command_id", "");
                let now_ms = i64_or(payload, "now_ms", 0);
                Ok(build_autocontinue_input_projection(
                    &statuses, command_id, now_ms,
                ))
            }
            "project_recovered_agent_result" => {
                let agent_id = str_or(payload, "agent_id", "");
                let source_task_id = str_or(payload, "source_task_id", "");
                let checkpoint = payload.get("checkpoint").filter(|v| !v.is_null());
                let log_text = opt_str(payload, "log_text");
                Ok(
                    project_recovered_agent_result(agent_id, source_task_id, checkpoint, log_text)
                        .unwrap_or(Value::Null),
                )
            }
            "project_recovered_run_result" => {
                let record = payload.get("record").unwrap_or(&Value::Null);
                let agent_id = str_or(payload, "agent_id", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                Ok(project_recovered_run_result(record, agent_id, swarm_run_id))
            }
            "validate_workspace_execution_context" => {
                let config = payload.get("config").unwrap_or(&Value::Null);
                let checkout_mismatch = bool_or(payload, "checkout_mismatch", false);
                match validate_workspace_execution_context(config, checkout_mismatch) {
                    Ok(v) => Ok(json!({"ok": true, "context": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "compute_delivery_dependencies" => {
                let status_map = map_field(payload, "status_map");
                let unread_ids = str_set(payload, "unread_ids");
                let is_terminated = bool_or(payload, "is_terminated", false);
                let swarm_key = str_or(payload, "swarm_key", "");
                let autocontinue_enabled = bool_or(payload, "autocontinue_enabled", false);
                Ok(compute_delivery_dependencies(
                    &status_map,
                    &unread_ids,
                    is_terminated,
                    swarm_key,
                    autocontinue_enabled,
                )
                .unwrap_or(Value::Null))
            }
            "filter_delivery_hints" => {
                let items = val_slice(payload, "items");
                let expected_run_id = opt_str(payload, "expected_run_id");
                let expected_epoch = i64_or(payload, "expected_epoch", 0);
                Ok(Value::Array(filter_delivery_hints(
                    &items,
                    expected_run_id,
                    expected_epoch,
                )))
            }
            "validate_authority_turn_page" => {
                let page = payload.get("page").unwrap_or(&Value::Null);
                let lane_id = str_or(payload, "lane_id", "main");
                let sequence = i64_or(payload, "sequence", 0);
                let request_limit = usize_or(payload, "request_limit", 64);
                let before = payload.get("before").and_then(Value::as_i64);
                let last_ordinal = payload.get("last_ordinal").and_then(Value::as_i64);
                let after_ordinal = payload.get("after_ordinal").and_then(Value::as_i64);
                let limit = payload
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let existing_count = usize_or(payload, "existing_count", 0);
                let continuation = bool_or(payload, "continuation", false);
                Ok(validate_authority_turn_page(
                    page,
                    lane_id,
                    sequence,
                    request_limit,
                    before,
                    last_ordinal,
                    after_ordinal,
                    limit,
                    existing_count,
                    continuation,
                ))
            }
            "check_detached_recovery" => {
                let sess = payload.get("sess").unwrap_or(&Value::Null);
                let source = payload.get("source").unwrap_or(&Value::Null);
                let turn = payload.get("turn").unwrap_or(&Value::Null);
                let after_turns = payload.get("after_turns");
                let user_id = i64_or(payload, "user_id", 0);
                Ok(json!(check_detached_recovery(
                    sess,
                    source,
                    turn,
                    after_turns,
                    user_id,
                )))
            }
            "check_continue_recovery_stage" => {
                let sess = payload.get("sess").unwrap_or(&Value::Null);
                let task_meta = payload.get("task_meta").unwrap_or(&Value::Null);
                let accepted = payload.get("accepted").filter(|v| !v.is_null());
                let current = payload.get("current").filter(|v| !v.is_null());
                let user_id = i64_or(payload, "user_id", 0);
                let allow_parent_completion = bool_or(payload, "allow_parent_completion", false);
                Ok(check_continue_recovery_stage(
                    sess,
                    task_meta,
                    accepted,
                    current,
                    user_id,
                    allow_parent_completion,
                ))
            }
            "check_sql_current_attempt" => {
                let attempt = str_or(payload, "attempt", "");
                let turn_id = str_or(payload, "turn_id", "");
                let task_id = str_or(payload, "task_id", "");
                let conv_id = str_or(payload, "conv_id", "");
                let aborted = bool_or(payload, "aborted", false);
                let allow_completion = bool_or(payload, "allow_completion", false);
                let accepted = payload.get("accepted").unwrap_or(&Value::Null);
                let current = payload.get("current").unwrap_or(&Value::Null);
                Ok(json!(check_sql_current_attempt(
                    attempt,
                    turn_id,
                    task_id,
                    conv_id,
                    aborted,
                    allow_completion,
                    accepted,
                    current,
                )))
            }
            "check_sql_current_run" => {
                let row = payload.get("row").filter(|v| !v.is_null());
                let receipt = payload.get("receipt").filter(|v| !v.is_null());
                let identity = payload.get("identity").unwrap_or(&Value::Null);
                let managed = bool_or(payload, "managed", true);
                let epoch = payload
                    .get("checkpoint_writer_epoch")
                    .and_then(Value::as_i64);
                Ok(json!(check_sql_current_run(
                    row, receipt, identity, managed, epoch
                )))
            }
            "project_continue_source_snapshot" => {
                let snapshot = payload.get("snapshot").unwrap_or(&Value::Null);
                let receipt = payload.get("receipt").unwrap_or(&Value::Null);
                let attempt = opt_str(payload, "attempt");
                let observed_status = opt_str(payload, "observed_status");
                Ok(project_continue_source_snapshot(
                    snapshot,
                    receipt,
                    attempt,
                    observed_status,
                ))
            }
            other => Err(format!("unknown recovery action: {other}")),
        }
    }

    fn dispatch_execution(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "gate_create" => {
                let id = self.alloc_handle();
                self.execution_gates
                    .insert(id, ExecutionAccountingEngine::new());
                Ok(json!({"handle": id}))
            }
            "gate_drop" => {
                let id = u64_field(payload, "handle")?;
                self.execution_gates.remove(&id);
                Ok(json!({"ok": true}))
            }
            "gate_record_cancelled" => {
                let id = u64_field(payload, "handle")?;
                let gate = self
                    .execution_gates
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown gate handle {id}"))?;
                gate.record_cancelled();
                Ok(json!({"ok": true}))
            }
            "gate_acquire" => {
                let id = u64_field(payload, "handle")?;
                let owner_key = str_or(payload, "owner_key", "").to_owned();
                let gate = self
                    .execution_gates
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown gate handle {id}"))?;
                gate.acquire(owner_key);
                Ok(json!({"ok": true}))
            }
            "gate_release" => {
                let id = u64_field(payload, "handle")?;
                let owner_key = str_or(payload, "owner_key", "");
                let gate = self
                    .execution_gates
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown gate handle {id}"))?;
                match gate.release(owner_key) {
                    Ok(()) => Ok(json!({"ok": true})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "gate_snapshot" => {
                let id = u64_field(payload, "handle")?;
                let gate = self
                    .execution_gates
                    .get(&id)
                    .ok_or_else(|| format!("unknown gate handle {id}"))?;
                Ok(gate.snapshot())
            }
            "beacon_create" => {
                let stall_timeout = match payload.get("stall_timeout") {
                    Some(Value::Null) => f64::INFINITY,
                    Some(v) => v.as_f64().unwrap_or(300.0),
                    None => 300.0,
                };
                let id = self.alloc_handle();
                self.beacons
                    .insert(id, ProgressBeaconState::new(stall_timeout));
                Ok(json!({"handle": id}))
            }
            "beacon_drop" => {
                let id = u64_field(payload, "handle")?;
                self.beacons.remove(&id);
                Ok(json!({"ok": true}))
            }
            "beacon_touch" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let note = str_or(payload, "note", "");
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.touch(agent_id, note, now);
                Ok(json!({"ok": true}))
            }
            "beacon_begin_persistence_wait" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let token = str_or(payload, "token", "");
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.begin_persistence_wait(agent_id, token, now);
                Ok(json!({"ok": true}))
            }
            "beacon_end_persistence_wait" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let token = str_or(payload, "token", "");
                let acknowledged = bool_or(payload, "acknowledged", true);
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.end_persistence_wait(agent_id, token, acknowledged, now);
                Ok(json!({"ok": true}))
            }
            "beacon_ensure_tracked" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.ensure_tracked(agent_id, now);
                Ok(json!({"ok": true}))
            }
            "beacon_mark_settled" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.mark_settled(agent_id, now);
                Ok(json!({"ok": true}))
            }
            "beacon_forget" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = str_or(payload, "agent_id", "");
                let b = self
                    .beacons
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                b.forget(agent_id);
                Ok(json!({"ok": true}))
            }
            "beacon_tracked_agents" => {
                let id = u64_field(payload, "handle")?;
                let b = self
                    .beacons
                    .get(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                Ok(json!(b.tracked_agents()))
            }
            "beacon_snapshot_rows" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = opt_str(payload, "agent_id");
                let b = self
                    .beacons
                    .get(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                Ok(b.snapshot_rows(agent_id))
            }
            "beacon_evaluate_judgements" => {
                let id = u64_field(payload, "handle")?;
                let agent_id = opt_str(payload, "agent_id");
                let mut bound_verdicts: HashMap<String, (bool, f64)> = HashMap::new();
                if let Some(obj) = payload.get("bound_verdicts").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(arr) = v.as_array() {
                            if arr.len() >= 2 {
                                bound_verdicts.insert(
                                    k.clone(),
                                    (
                                        arr[0].as_bool().unwrap_or(false),
                                        arr[1].as_f64().unwrap_or(0.0),
                                    ),
                                );
                            }
                        }
                    }
                }
                let frozen = bool_or(payload, "frozen", false);
                let floor = f64_or(payload, "floor", 0.0);
                let now = f64_or(payload, "now", 0.0);
                let b = self
                    .beacons
                    .get(&id)
                    .ok_or_else(|| format!("unknown beacon handle {id}"))?;
                Ok(b.evaluate_judgements(agent_id, &bound_verdicts, frozen, floor, now))
            }
            "plan_child_execution_limits" => {
                let max_tokens = payload.get("max_tokens").and_then(Value::as_i64);
                let max_tool_calls = payload.get("max_tool_calls").and_then(Value::as_i64);
                let deadline = payload.get("deadline").cloned().unwrap_or(Value::Null);
                let used_input = i64_or(payload, "used_input", 0);
                let used_output = i64_or(payload, "used_output", 0);
                let child_input = i64_or(payload, "child_input", 0);
                let child_output = i64_or(payload, "child_output", 0);
                let admitted_tools = i64_or(payload, "admitted_tools", 0);
                let wave_size = i64_or(payload, "wave_size", 1);
                Ok(plan_child_execution_limits(
                    max_tokens,
                    max_tool_calls,
                    deadline,
                    used_input,
                    used_output,
                    child_input,
                    child_output,
                    admitted_tools,
                    wave_size,
                ))
            }
            "swarm_tool_error" => {
                let code = str_or(payload, "code", "");
                let retryable = bool_or(payload, "retryable", false);
                let message = str_or(payload, "message", "");
                let next_action = str_or(payload, "next_action", "");
                let context = map_field(payload, "context");
                Ok(json!(swarm_tool_error(
                    code,
                    retryable,
                    message,
                    next_action,
                    &context
                )))
            }
            "spawn_launch_handle" => {
                let task_id = str_or(payload, "task_id", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let is_followup = bool_or(payload, "is_followup", false);
                let orchestration = payload.get("orchestration").unwrap_or(&Value::Null);
                let read_only_orchestration = bool_or(payload, "read_only_orchestration", false);
                let specs = val_slice(payload, "specs");
                let poll_wait_cap_s = i64_or(payload, "poll_wait_cap_s", 300);
                let deduped_dropped = val_slice(payload, "deduped_dropped");
                Ok(spawn_launch_handle(
                    task_id,
                    swarm_run_id,
                    swarm_key,
                    is_followup,
                    orchestration,
                    read_only_orchestration,
                    &specs,
                    poll_wait_cap_s,
                    &deduped_dropped,
                ))
            }
            "normalize_spawn_specs" => {
                let agents_data = val_slice(payload, "agents_data");
                let legacy_retry_override =
                    payload.get("legacy_retry_override").and_then(Value::as_i64);
                let retry_ceiling = i64_or(payload, "retry_ceiling", 3);
                let retained_binding = payload.get("retained_binding").filter(|v| !v.is_null());
                match normalize_spawn_specs(
                    &agents_data,
                    legacy_retry_override,
                    retry_ceiling,
                    retained_binding,
                ) {
                    Ok(specs) => Ok(json!({"ok": true, "specs": specs})),
                    Err(err_val) => Ok(json!({"ok": false, "error": err_val})),
                }
            }
            "env_truthy" => {
                let raw = str_or(payload, "raw", "");
                let default = bool_or(payload, "default", false);
                Ok(json!(env_truthy(raw, default)))
            }
            "swarm_key_for" => {
                let conv_id = opt_str(payload, "conv_id");
                let task_id = opt_str(payload, "task_id");
                Ok(json!(swarm_key_for(conv_id, task_id)))
            }
            "build_persist_config" => {
                let cfg = payload.get("cfg").unwrap_or(&Value::Null);
                let model = str_or(payload, "model", "");
                let thinking_enabled = payload.get("thinking_enabled").unwrap_or(&Value::Null);
                let project_path = str_or(payload, "project_path", "");
                let parent_cfg = payload.get("parent_cfg").unwrap_or(&Value::Null);
                let user_id = payload.get("user_id").unwrap_or(&Value::Null);
                let tool_catalog = payload.get("tool_catalog").filter(|v| !v.is_null());
                Ok(build_persist_config(
                    cfg,
                    model,
                    thinking_enabled,
                    project_path,
                    parent_cfg,
                    user_id,
                    tool_catalog,
                ))
            }
            "validate_log_components" => {
                let task_id = opt_str(payload, "task_id");
                let agent_id = opt_str(payload, "agent_id");
                Ok(json!(validate_log_components(task_id, agent_id)))
            }
            "checkpoint_marker" => {
                let durable_messages = payload.get("durable_messages").filter(|v| !v.is_null());
                let settled = payload.get("settled").filter(|v| !v.is_null());
                let result = payload.get("result").unwrap_or(&Value::Null);
                let messages = payload.get("messages").unwrap_or(&Value::Null);
                Ok(
                    checkpoint_marker(durable_messages, settled, result, messages)
                        .unwrap_or(Value::Null),
                )
            }
            "appended_messages" => {
                let durable_messages = payload.get("durable_messages").filter(|v| !v.is_null());
                let base_checkpoint_id = str_or(payload, "base_checkpoint_id", "");
                let messages = payload.get("messages").unwrap_or(&Value::Null);
                Ok(
                    appended_messages(durable_messages, base_checkpoint_id, messages)
                        .map(Value::Array)
                        .unwrap_or(Value::Null),
                )
            }
            "presence_edited_path" => {
                let fn_name = str_or(payload, "fn_name", "");
                let args = payload.get("args").unwrap_or(&Value::Null);
                let (path, kind) = presence_edited_path(fn_name, args);
                Ok(json!({"path": path, "kind": kind}))
            }
            "project_tool_event" => {
                let tool_log = val_slice(payload, "tool_log");
                let tool_count = usize_or(payload, "tool_count", 0);
                let child_id = str_or(payload, "child_id", "");
                let rounds_used = i64_or(payload, "rounds_used", 0);
                let model = str_or(payload, "model", "");
                let event = payload.get("event").unwrap_or(&Value::Null);
                let tool_result_has_error = bool_or(payload, "tool_result_has_error", false);
                let now_ms = i64_or(payload, "now_ms", 0);
                Ok(project_tool_event(
                    tool_log,
                    tool_count,
                    child_id,
                    rounds_used,
                    model,
                    event,
                    tool_result_has_error,
                    now_ms,
                ))
            }
            "validate_retained_assignment_context" => {
                let context = payload.get("context").unwrap_or(&Value::Null);
                let spec_id = str_or(payload, "spec_id", "");
                let retained_agent_id = str_or(payload, "retained_agent_id", "");
                let retained_run_id = str_or(payload, "retained_run_id", "");
                match validate_retained_assignment_context(
                    context,
                    spec_id,
                    retained_agent_id,
                    retained_run_id,
                ) {
                    Ok(()) => Ok(json!({"ok": true})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "normalize_spawn_limits" => {
                let cfg = payload.get("cfg").unwrap_or(&Value::Null);
                let parallel_ceiling = i64_or(payload, "parallel_ceiling", 8);
                let retry_ceiling = i64_or(payload, "retry_ceiling", 1);
                let orchestration = payload.get("orchestration").unwrap_or(&Value::Null);
                Ok(normalize_spawn_limits(
                    cfg,
                    parallel_ceiling,
                    retry_ceiling,
                    orchestration,
                ))
            }
            "check_existing_session_orchestration" => {
                let read_only = bool_or(payload, "read_only_orchestration", false);
                let existing = payload.get("existing_contract").unwrap_or(&Value::Null);
                Ok(check_existing_session_orchestration(read_only, existing))
            }
            "build_spawn_parent_cfg" => {
                let template_cfg = payload.get("template_cfg").unwrap_or(&Value::Null);
                let template_tools = payload.get("template_tools").unwrap_or(&Value::Null);
                let continuation_source = str_or(payload, "continuation_source", "");
                let task_id = str_or(payload, "task_id", "");
                let task_meta = payload.get("task_meta").unwrap_or(&Value::Null);
                let all_tool_names = str_vec(payload, "all_tool_names");
                let cfg_browser_client_id = payload
                    .get("cfg_browser_client_id")
                    .filter(|v| !v.is_null());
                let orchestration = payload.get("orchestration").unwrap_or(&Value::Null);
                let read_only = bool_or(payload, "read_only_orchestration", false);
                Ok(build_spawn_parent_cfg(
                    template_cfg,
                    template_tools,
                    continuation_source,
                    task_id,
                    task_meta,
                    &all_tool_names,
                    cfg_browser_client_id,
                    orchestration,
                    read_only,
                ))
            }
            "build_spawn_more_event" => {
                let swarm_key = str_or(payload, "swarm_key", "");
                let accepted_specs = val_slice(payload, "accepted_specs");
                Ok(build_spawn_more_event(swarm_key, &accepted_specs))
            }
            "parse_await_tool_args" => {
                let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
                let max_wait_s = f64_or(payload, "max_wait_s", 60.0);
                Ok(parse_await_tool_args(fn_args, max_wait_s))
            }
            "parse_get_agent_result_args" => {
                let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
                Ok(parse_get_agent_result_args(fn_args))
            }
            "classify_tool_exception" => {
                let fn_name = str_or(payload, "fn_name", "");
                let phase = str_or(payload, "phase", "dispatch");
                let exc_type = str_or(payload, "exc_type", "Exception");
                let exc_msg = str_or(payload, "exc_msg", "");
                let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
                let is_worker = bool_or(payload, "is_worker", false);
                let controls = str_vec(payload, "controls");
                Ok(json!(classify_tool_exception(
                    fn_name, phase, exc_type, exc_msg, fn_args, is_worker, &controls,
                )))
            }
            "check_native_actor_checkpoints_needed" => {
                let specs = val_slice(payload, "specs");
                let agents = val_slice(payload, "agents");
                let is_continue = bool_or(payload, "is_continue", false);
                Ok(json!(check_native_actor_checkpoints_needed(
                    &specs,
                    &agents,
                    is_continue,
                )))
            }
            "build_continue_parent_cfg" => {
                let original = payload.get("original").unwrap_or(&Value::Null);
                let child_policy_cfg = payload.get("child_policy_cfg").unwrap_or(&Value::Null);
                let child_conv_policy = payload.get("child_conv_policy").unwrap_or(&Value::Null);
                let workspace_policy = payload.get("workspace_policy").unwrap_or(&Value::Null);
                let resume_task_id = str_or(payload, "resume_task_id", "");
                let resume_attempt_id = payload.get("resume_attempt_id").unwrap_or(&Value::Null);
                Ok(build_continue_parent_cfg(
                    original,
                    child_policy_cfg,
                    child_conv_policy,
                    workspace_policy,
                    resume_task_id,
                    resume_attempt_id,
                ))
            }
            "intersect_continue_roots" => {
                let restored_roots = map_field(payload, "restored_roots");
                let restored_real_paths = map_field(payload, "restored_real_paths");
                let routed_currents = map_field(payload, "routed_currents");
                let current_roots = map_field(payload, "current_roots");
                let current_real_paths = map_field(payload, "current_real_paths");
                let mapped_originals = map_field(payload, "mapped_originals");
                match intersect_continue_roots(
                    &restored_roots,
                    &restored_real_paths,
                    &routed_currents,
                    &current_roots,
                    &current_real_paths,
                    &mapped_originals,
                ) {
                    Ok(roots) => Ok(json!({"ok": true, "roots": Value::Object(roots)})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "plan_stale_session_cleanup" => {
                let entries = val_slice(payload, "entries");
                let now = f64_or(payload, "now", 0.0);
                let ttl_seconds = f64_or(payload, "ttl_seconds", 1800.0);
                let max_sessions = usize_or(payload, "max_sessions", 10);
                Ok(plan_stale_session_cleanup(
                    &entries,
                    now,
                    ttl_seconds,
                    max_sessions,
                ))
            }
            "validate_agent_page_response" => {
                let page = payload.get("page").unwrap_or(&Value::Null);
                let exact_cut = bool_or(payload, "exact_cut", false);
                let prev_cut = opt_str(payload, "prev_snapshot_cut");
                let prev_after = opt_str(payload, "prev_after");
                match validate_agent_page_response(page, exact_cut, prev_cut, prev_after) {
                    Ok(res) => Ok(json!({"ok": true, "result": res})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "build_run_result_record" => {
                let owner = i64_or(payload, "owner", 0);
                let tenant_id = payload.get("tenant_id").unwrap_or(&Value::Null);
                let conversation_id = str_or(payload, "conversation_id", "");
                let swarm_key = str_or(payload, "swarm_key", "");
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                let agent_id = str_or(payload, "agent_id", "");
                let role = str_or(payload, "role", "");
                let objective = str_or(payload, "objective", "");
                let status = str_or(payload, "status", "");
                let result = map_field(payload, "result");
                let recorded_at_ms = i64_or(payload, "recorded_at_ms", 0);
                let format = str_or(payload, "format", "");
                Ok(build_run_result_record(
                    owner,
                    tenant_id,
                    conversation_id,
                    swarm_key,
                    swarm_run_id,
                    agent_id,
                    role,
                    objective,
                    status,
                    &result,
                    recorded_at_ms,
                    format,
                ))
            }
            "validate_run_result_record" => {
                let row = payload.get("row").unwrap_or(&Value::Null);
                let format = str_or(payload, "format", "");
                let owner = i64_or(payload, "owner", 0);
                let swarm_run_id = str_or(payload, "swarm_run_id", "");
                let agent_id = str_or(payload, "agent_id", "");
                match validate_run_result_record(row, format, owner, swarm_run_id, agent_id) {
                    Ok(v) => Ok(json!({"ok": true, "value": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "validate_resumable_rows" => {
                let rows = payload.get("rows").unwrap_or(&Value::Null);
                match validate_resumable_rows(rows) {
                    Ok(keys) => Ok(json!({"ok": true, "keys": keys})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "plan_archive_snapshot" => {
                let swarm_key = str_or(payload, "swarm_key", "");
                let row = payload.get("row").unwrap_or(&Value::Null);
                Ok(plan_archive_snapshot(swarm_key, row))
            }
            other => Err(format!("unknown execution action: {other}")),
        }
    }

    fn dispatch_orchestrator(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "validate_assignment_specs" => {
                let specs = val_slice(payload, "specs");
                match validate_assignment_specs(&specs) {
                    Ok(()) => Ok(json!({"ok": true})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "filter_by_name_maps" => {
                let carrier = map_field(payload, "carrier");
                let selected = str_set(payload, "selected");
                Ok(Value::Object(filter_by_name_maps(&carrier, &selected)))
            }
            "build_assignment_context" => {
                let policy_config = map_field(payload, "policy_config");
                let conv_tool_policy = map_field(payload, "conv_tool_policy");
                let tools = val_slice(payload, "tools");
                let tool_names = str_vec(payload, "tool_names");
                let model = str_or(payload, "model", "");
                let project_path = str_or(payload, "project_path", "");
                let thinking_enabled = payload.get("thinking_enabled").unwrap_or(&Value::Null);
                let principal = payload.get("principal").cloned().unwrap_or(Value::Null);
                let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
                let execution_context = payload
                    .get("execution_context")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let parent_task_id = str_or(payload, "parent_task_id", "");
                let parent_conversation_id = str_or(payload, "parent_conversation_id", "");
                let parent_turn_id = str_or(payload, "parent_turn_id", "");
                let parent_attempt_id = str_or(payload, "parent_attempt_id", "");
                let transient_runtime = bool_or(payload, "transient_runtime", false);
                let requirement_source = payload
                    .get("requirement_source")
                    .cloned()
                    .unwrap_or(Value::Null);
                match build_assignment_context(
                    &policy_config,
                    &conv_tool_policy,
                    tools,
                    &tool_names,
                    model,
                    project_path,
                    thinking_enabled,
                    principal,
                    tenant_id,
                    execution_context,
                    parent_task_id,
                    parent_conversation_id,
                    parent_turn_id,
                    parent_attempt_id,
                    transient_runtime,
                    requirement_source,
                ) {
                    Ok(ctx) => Ok(json!({"ok": true, "context": ctx})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "build_retained_proxy_parent" => {
                let context = map_field(payload, "context");
                let owner = i64_or(payload, "owner", 0);
                let principal_tenant = opt_str(payload, "principal_tenant");
                let principal_payload = payload.get("principal_payload").unwrap_or(&Value::Null);
                let session_owner = i64_or(payload, "session_owner", 0);
                let session_tenant = str_or(payload, "session_tenant", "");
                let session_conv_id = str_or(payload, "session_conv_id", "");
                let session_multi_agent = str_or(payload, "session_multi_agent", "");
                match build_retained_proxy_parent(
                    &context,
                    owner,
                    principal_tenant,
                    principal_payload,
                    session_owner,
                    session_tenant,
                    session_conv_id,
                    session_multi_agent,
                ) {
                    Ok(parent) => Ok(json!({"ok": true, "parent": parent})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "normalize_master_limits" => Ok(normalize_master_limits(
                payload.get("max_parallel"),
                payload.get("max_retries"),
                i64_or(payload, "parallel_ceiling", 8),
                i64_or(payload, "retry_ceiling", 1),
            )),
            "build_parent_task_proxy" => Ok(build_parent_task_proxy(
                str_or(payload, "task_id", ""),
                str_or(payload, "conv_id", ""),
                payload.get("user_id").unwrap_or(&Value::Null),
                str_or(payload, "model", ""),
                payload.get("parent_task_meta").unwrap_or(&Value::Null),
                &map_field(payload, "parent_config"),
                &map_field(payload, "execution_context"),
            )),
            "build_agent_start_event" => Ok(build_agent_start_event(
                str_or(payload, "spec_id", ""),
                str_or(payload, "role", ""),
                str_or(payload, "objective", ""),
                str_or(payload, "model", ""),
            )),
            "build_spawning_event" => Ok(build_spawning_event(
                opt_str(payload, "swarm_key"),
                val_slice(payload, "agents"),
                bool_or(payload, "rehydrate", false),
                usize_or(payload, "preloaded", 0),
            )),
            "normalize_terminal_status" => Ok(json!(normalize_terminal_status(
                str_or(payload, "status", ""),
                str_or(payload, "error_message", ""),
            ))),
            "build_await_pending_input_response" => Ok(build_await_pending_input_response(
                str_vec(payload, "remaining_ids"),
                str_vec(payload, "unknown"),
                str_or(payload, "mode", "any"),
            )),
            "build_await_completed_payloads" => Ok(Value::Array(build_await_completed_payloads(
                &str_vec(payload, "completed_ids"),
                &map_field(payload, "entries"),
                &map_field(payload, "recovered_partial_outputs"),
            ))),
            "plan_rehydrate_surviving_candidates" => {
                Ok(json!(plan_rehydrate_surviving_candidates(
                    &val_slice(payload, "specs"),
                    &val_slice(payload, "persisted_agents"),
                    bool_or(payload, "resume_parent_stop", false),
                )))
            }
            "evaluate_wait_covers_pending" => Ok(json!(evaluate_wait_covers_pending(
                &str_vec(payload, "ids"),
                bool_or(payload, "has_on_settled", false),
                bool_or(payload, "terminated", false),
                bool_or(payload, "aborted", false),
                bool_or(payload, "restart_suspended", false),
                bool_or(payload, "stop_stalled", false),
                &str_vec(payload, "required_spec_ids"),
                &str_set(payload, "result_ids"),
            ))),
            "evaluate_delivery_settled" => Ok(json!(evaluate_delivery_settled(
                &str_vec(payload, "required_spec_ids"),
                &str_set(payload, "result_ids"),
            ))),
            "build_role_policy" => Ok(json!(build_role_policy(
                str_or(payload, "base_suffix", ""),
                str_or(payload, "role", ""),
                bool_or(payload, "is_retained", false),
                bool_or(payload, "is_read_only", false),
            ))),
            "build_artifact_hint" => Ok(json!(build_artifact_hint(&str_vec(payload, "keys")))),
            "prepare_agent_tools" => {
                let art_tools = payload
                    .get("artifact_tools")
                    .and_then(Value::as_array)
                    .cloned();
                let retained = payload.get("retained_selected").and_then(|v| {
                    v.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                });
                Ok(Value::Array(prepare_agent_tools(
                    val_slice(payload, "tools"),
                    art_tools,
                    retained,
                )))
            }
            "plan_invocation_event" => Ok(plan_invocation_event(
                payload.get("event").unwrap_or(&Value::Null),
                i64_or(payload, "round_offset", 0),
                i64_or(payload, "current_rounds", 0),
                str_or(payload, "current_card_phase", ""),
                str_or(payload, "current_model", ""),
                str_or(payload, "child_model", ""),
            )),
            "compute_checkpoint_state" => Ok(compute_checkpoint_state(
                payload.get("child_meta").unwrap_or(&Value::Null),
                i64_or(payload, "round_offset", 0),
                i64_or(payload, "rounds", 0),
                payload.get("usage").unwrap_or(&Value::Null),
            )),
            "settle_invocation_outcome" => Ok(settle_invocation_outcome(
                opt_str(payload, "verdict_status"),
                bool_or(payload, "verdict_is_content_filter", false),
                payload.get("exc_info").filter(|v| !v.is_null()),
                payload.get("child_meta").unwrap_or(&Value::Null),
                payload.get("usage").unwrap_or(&Value::Null),
                bool_or(payload, "has_child", false),
                bool_or(payload, "swarm_parent_stopped", false),
                str_or(payload, "current_checkpoint_phase", "ready"),
            )),
            "format_artifact_tool_reply" => Ok(json!(format_artifact_tool_reply(
                str_or(payload, "kind", ""),
                str_or(payload, "key", ""),
                i64_or(payload, "content_len", 0),
                &str_vec(payload, "available"),
                str_or(payload, "tag", ""),
                bool_or(payload, "quote_key_in_err", false),
            ))),
            "plan_run_one_step" => Ok(plan_run_one_step(
                i64_or(payload, "attempt", 0),
                i64_or(payload, "effective_retries", 0),
                bool_or(payload, "invocation_owned", false),
                str_or(payload, "status", ""),
                str_or(payload, "error_message", ""),
                bool_or(payload, "aborted", false),
                bool_or(payload, "is_aborted_exc", false),
            )),
            "build_named_swarm_error" => Ok(json!(build_named_swarm_error(
                str_or(payload, "kind", ""),
                payload.get("params").unwrap_or(&Value::Null),
            ))),
            "check_session_matches_task" => Ok(json!(check_session_matches_task(
                i64_or(payload, "session_user_id", -1),
                i64_or(payload, "task_user_id", -2),
                str_or(payload, "session_conv_id", ""),
                str_or(payload, "task_conv_id", ""),
                str_or(payload, "session_task_id", ""),
                str_or(payload, "task_id", ""),
                str_or(payload, "session_tenant_scope", ""),
                str_or(payload, "task_tenant_scope", ""),
            ))),
            "check_idle_timeout_trigger" => Ok(json!(check_idle_timeout_trigger(
                &str_vec(payload, "ids_in"),
                payload.get("result").unwrap_or(&Value::Null),
            ))),
            "format_message_error_result" => Ok(json!(format_message_error_result(
                &map_field(payload, "result"),
                str_or(payload, "next_action", ""),
            ))),
            other => Err(format!("unknown orchestrator action: {other}")),
        }
    }

    fn dispatch_lifecycle(&mut self, payload: &Value) -> Result<Value, String> {
        match req_str(payload, "action")? {
            "normalize_timeout" => Ok(json!(normalize_timeout(
                payload.get("raw"),
                f64_or(payload, "default", 2.0),
            ))),
            "retired_aliases_to_prune" => Ok(json!(retired_aliases_to_prune(
                &map_field(payload, "aliases"),
                &str_set(payload, "active_keys"),
                usize_or(payload, "cap", 8),
            ))),
            "build_active_swarm_summary" => Ok(build_active_swarm_summary(
                str_or(payload, "swarm_key", ""),
                str_or(payload, "swarm_id", ""),
                str_or(payload, "conv_id", ""),
                val_slice(payload, "agents"),
                &map_field(payload, "messages"),
                payload.get("created_at").unwrap_or(&Value::Null),
            )),
            "plan_retire_previous_run" => Ok(plan_retire_previous_run(
                str_or(payload, "swarm_run_id", ""),
                payload.get("header").unwrap_or(&Value::Null),
                payload.get("identity").filter(|v| !v.is_null()),
                payload.get("previous_identity").filter(|v| !v.is_null()),
            )),
            "plan_stop_swarm_agent" => Ok(plan_stop_swarm_agent(
                bool_or(payload, "has_session", false),
                str_or(payload, "status", ""),
                bool_or(payload, "kill_ok", false),
            )),
            "extract_session_owner_task" => Ok(json!(extract_session_owner_task(
                payload.get("sess").unwrap_or(&Value::Null),
            ))),
            "check_terminated_recovery_allowed" => Ok(json!(check_terminated_recovery_allowed(
                payload.get("sess").unwrap_or(&Value::Null),
            ))),
            "build_rebuild_tool_cfg" => Ok(build_rebuild_tool_cfg(
                payload.get("config").unwrap_or(&Value::Null),
            )),
            "validate_continue_tool_receipt" => {
                match validate_continue_tool_receipt(
                    payload.get("names"),
                    &map_field(payload, "renamed"),
                ) {
                    Ok(names) => Ok(json!({"ok": true, "names": names})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "build_rollback_config" => Ok(build_rollback_config(
                payload.get("sess_config").unwrap_or(&Value::Null),
                str_or(payload, "attempt_id", ""),
                str_or(payload, "task_id", ""),
            )),
            "build_startup_execution_parent" => Ok(build_startup_execution_parent(
                str_or(payload, "task_id", ""),
                str_or(payload, "conv_id", ""),
                i64_or(payload, "owner_user_id", 0),
                payload.get("principal_tenant").unwrap_or(&Value::Null),
                payload.get("principal_payload").unwrap_or(&Value::Null),
                &map_field(payload, "parent_cfg"),
                &map_field(payload, "execution_context"),
                opt_str(payload, "worker_claim_task_id"),
                bool_or(payload, "has_config_req_source", false),
                payload.get("config_req_source"),
            )),
            "check_sql_session_current" => Ok(json!(check_sql_session_current(
                payload.get("current").unwrap_or(&Value::Null),
                payload.get("row").unwrap_or(&Value::Null),
                bool_or(payload, "is_continue", false),
                payload.get("durable_config").unwrap_or(&Value::Null),
                i64_or(payload, "expected_epoch", 0),
            ))),
            "build_run_identity" => Ok(build_run_identity(
                str_or(payload, "swarm_key", ""),
                payload.get("row").unwrap_or(&Value::Null),
                i64_or(payload, "owner_id", 0),
                str_or(payload, "normalized_project_path", ""),
            )),
            "build_admit_handoff_payload" => Ok(build_admit_handoff_payload(
                &map_field(payload, "identity"),
                str_or(payload, "caller_task_id", ""),
                payload.get("turn_id").unwrap_or(&Value::Null),
                payload.get("attempt_id").unwrap_or(&Value::Null),
                str_or(payload, "stage", ""),
                bool_or(payload, "continue_binding", false),
                i64_or(payload, "checkpoint_writer_epoch", 0),
            )),
            "build_rebind_continue_payload" => Ok(build_rebind_continue_payload(
                &map_field(payload, "identity"),
                str_or(payload, "save_mode", "continue_rebind"),
                payload.get("expected_updated_at").unwrap_or(&Value::Null),
                payload.get("config").unwrap_or(&Value::Null),
                str_or(payload, "caller_task_id", ""),
                payload.get("turn_id").unwrap_or(&Value::Null),
                payload.get("attempt_id").unwrap_or(&Value::Null),
                bool_or(payload, "activation_failed", false),
                bool_or(payload, "unbound_only", false),
            )),
            "validate_rebind_continue_response" => {
                match validate_rebind_continue_response(
                    payload.get("result").unwrap_or(&Value::Null),
                    bool_or(payload, "activation_failed", false),
                ) {
                    Ok(epoch) => Ok(json!({"ok": true, "epoch": epoch})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "validate_agent_state_row" => {
                match validate_agent_state_row(
                    payload.get("row").unwrap_or(&Value::Null),
                    str_or(payload, "agent_id", ""),
                ) {
                    Ok(v) => Ok(json!({"ok": true, "row": v})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "classify_retirement_outcome" => Ok(json!(classify_retirement_outcome(
                bool_or(payload, "is_error", false),
                bool_or(payload, "is_storage_error", false),
                bool_or(payload, "retryable", false),
                str_or(payload, "code", ""),
                payload.get("ack").unwrap_or(&Value::Null),
            ))),
            "check_dispose_run_receipt" => Ok(check_dispose_run_receipt(
                payload.get("receipt").unwrap_or(&Value::Null),
                payload.get("identity").unwrap_or(&Value::Null),
                str_or(payload, "disposition", ""),
            )),
            "scan_snapshot_turn_page" => Ok(scan_snapshot_turn_page(
                &val_slice(payload, "turns"),
                payload.get("snapshot").unwrap_or(&Value::Null),
                &str_set(payload, "wanted"),
                &map_field(payload, "fallback_obs_map"),
                usize_or(payload, "scanned", 0),
                usize_or(payload, "max_rows", 2000),
            )),
            "stamp_turn_projection" => Ok(stamp_turn_projection(
                payload.get("projection").unwrap_or(&Value::Null),
                payload.get("snapshot").unwrap_or(&Value::Null),
                &str_set(payload, "wanted"),
                &map_field(payload, "fallback_obs_map"),
            )),
            "diff_mailbox_messages" => Ok(Value::Array(diff_mailbox_messages(
                &val_slice(payload, "previous"),
                &val_slice(payload, "current"),
            ))),
            "plan_inject_messages" => Ok(plan_inject_messages(
                &val_slice(payload, "mailbox_messages"),
                &val_slice(payload, "existing_messages"),
                str_or(payload, "mailbox_key", ""),
            )),
            "format_failure_signature" => Ok(json!(format_failure_signature(
                str_or(payload, "exc_type", "Exception"),
                opt_str(payload, "code"),
                opt_str(payload, "filename"),
                opt_str(payload, "func_name"),
            ))),
            "build_retained_manage_error" => Ok(json!(build_retained_manage_error(
                bool_or(payload, "is_storage", false),
                str_or(payload, "message", ""),
                bool_or(payload, "retryable", false),
            ))),
            "build_retained_read_result" => Ok(build_retained_read_result(
                &map_field(payload, "outcome"),
                str_or(payload, "agent_id", ""),
                payload.get("operation").unwrap_or(&Value::Null),
            )),
            "project_continuation_header" => Ok(project_continuation_header(
                payload.get("row").unwrap_or(&Value::Null),
                payload
                    .get("external_blocker")
                    .cloned()
                    .unwrap_or(Value::Null),
            )),
            "format_surviving_command_error" => Ok(json!(format_surviving_command_error(
                bool_or(payload, "is_os_error", false),
                str_or(payload, "exc_type", ""),
                str_or(payload, "tool_call_id", ""),
                payload.get("pgid").unwrap_or(&Value::Null),
                str_or(payload, "command_repr", ""),
            ))),
            "summarize_autocontinue_updates" => Ok(summarize_autocontinue_updates(
                &val_slice(payload, "updates"),
                opt_str(payload, "expected_run_id"),
            )),
            "plan_stage_tool_results" => Ok(Value::Array(plan_stage_tool_results(
                &val_slice(payload, "pending"),
                &val_slice(payload, "payloads"),
                str_or(payload, "expected_run_id", ""),
                i64_or(payload, "expected_epoch", 0),
            ))),
            "validate_recover_session_row" => Ok(validate_recover_session_row(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("row_owner").and_then(Value::as_i64),
                i64_or(payload, "owner", 0),
                str_or(payload, "conv_id", ""),
                str_or(payload, "task_id", ""),
                str_or(payload, "row_tenant_scope", ""),
                str_or(payload, "task_tenant_scope", ""),
                str_or(payload, "swarm_run_id", ""),
                str_or(payload, "agent_id", ""),
            )),
            "check_sql_scope_match" => Ok(json!(check_sql_scope_match(
                payload.get("identity").unwrap_or(&Value::Null),
                i64_or(payload, "owner", 0),
                str_or(payload, "tenant", ""),
                str_or(payload, "conv_id", ""),
                str_or(payload, "norm_project", ""),
            ))),
            "normalize_prune_entry_limit" => Ok(json!(normalize_prune_entry_limit(
                payload.get("raw"),
                i64_or(payload, "default_limit", 512),
                i64_or(payload, "hard_limit", 16384),
            ))),
            other => Err(format!("unknown lifecycle action: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_smoke_across_all_ops() {
        let mut rpc = RpcState::new();
        assert_eq!(rpc.dispatch_op("health", &json!({})).unwrap()["ok"], true);

        // dag
        let dag_res = rpc
            .dispatch_op(
                "dag",
                &json!({
                    "action": "resolve_execution_order",
                    "specs": [
                        {"id": "b", "priority": 0, "depends_on": ["a"]},
                        {"id": "a", "priority": 0, "depends_on": []},
                    ]
                }),
            )
            .unwrap();
        assert_eq!(dag_res["ok"], true);
        assert_eq!(dag_res["waves"], json!([["a"], ["b"]]));

        // contracts
        let parsed = rpc
            .dispatch_op(
                "contracts",
                &json!({
                    "action": "parse_structured_answer",
                    "text": "{\"ok\": true}",
                    "schema": {"type": "object", "required": ["ok"], "properties": {"ok": {"type": "boolean"}}}
                }),
            )
            .unwrap();
        assert_eq!(parsed["error"], "");
        assert_eq!(parsed["value"], json!({"ok": true}));

        // artifact_store stateful
        let h = rpc
            .dispatch_op("artifact_store", &json!({"action": "create"}))
            .unwrap()["handle"]
            .as_u64()
            .unwrap();
        rpc.dispatch_op(
            "artifact_store",
            &json!({"action": "put", "handle": h, "key": "k1", "content": "hello", "writer": "a1", "tags": ["t"], "now": 10.0}),
        )
        .unwrap();
        assert_eq!(
            rpc.dispatch_op(
                "artifact_store",
                &json!({"action": "get", "handle": h, "key": "k1", "now": 11.0})
            )
            .unwrap(),
            json!("hello")
        );

        // execution gate + beacon stateful
        let gh = rpc
            .dispatch_op("execution", &json!({"action": "gate_create"}))
            .unwrap()["handle"]
            .as_u64()
            .unwrap();
        rpc.dispatch_op(
            "execution",
            &json!({"action": "gate_acquire", "handle": gh, "owner_key": "k"}),
        )
        .unwrap();
        assert_eq!(
            rpc.dispatch_op(
                "execution",
                &json!({"action": "gate_snapshot", "handle": gh})
            )
            .unwrap()["active"],
            1
        );
        rpc.dispatch_op(
            "execution",
            &json!({"action": "gate_release", "handle": gh, "owner_key": "k"}),
        )
        .unwrap();
        assert_eq!(
            rpc.dispatch_op(
                "execution",
                &json!({"action": "gate_snapshot", "handle": gh})
            )
            .unwrap()["active"],
            0
        );

        // registry
        let roles = rpc
            .dispatch_op(
                "registry",
                &json!({"action": "agent_roles", "vu_role_prompt": "VU"}),
            )
            .unwrap();
        assert_eq!(roles["virtual_user"]["system_prompt_suffix"], "VU");

        // result_format
        assert_eq!(
            rpc.dispatch_op(
                "result_format",
                &json!({"action": "format_commas", "n": 1234567})
            )
            .unwrap(),
            json!("1,234,567")
        );

        // presentation
        let snap = rpc
            .dispatch_op(
                "presentation",
                &json!({"action": "swarm_snapshot_for_browser", "value": {"agents": []}}),
            )
            .unwrap();
        assert_eq!(snap["changed"], false);

        // snapshot
        assert_eq!(
            rpc.dispatch_op(
                "snapshot",
                &json!({"action": "checkpoint_outcome", "checkpoint": {"status": "completed"}})
            )
            .unwrap(),
            json!("completed")
        );

        // messages
        assert_eq!(
            rpc.dispatch_op(
                "messages",
                &json!({"action": "html_escape", "text": "<a&b>"})
            )
            .unwrap(),
            json!("&lt;a&amp;b&gt;")
        );

        // recovery
        assert_eq!(
            rpc.dispatch_op(
                "recovery",
                &json!({"action": "checkpoint_recovery_error", "agent": {"rounds_used": 1, "messages": []}})
            )
            .unwrap(),
            json!("restart_checkpoint_invalid")
        );

        // orchestrator
        assert_eq!(
            rpc.dispatch_op(
                "orchestrator",
                &json!({"action": "normalize_terminal_status", "status": "completed", "error_message": "boom"})
            )
            .unwrap(),
            json!("failed")
        );

        // lifecycle
        assert_eq!(
            rpc.dispatch_op(
                "lifecycle",
                &json!({"action": "plan_stop_swarm_agent", "has_session": true, "status": "running", "kill_ok": true})
            )
            .unwrap()["outcome"],
            json!("stopped")
        );
    }
}

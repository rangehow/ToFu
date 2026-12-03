//! Unified JSON-lines RPC dispatcher and stateful handle store for `tofu-agent-core`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::archive_policy::{
    build_worker_wire_frame, compute_gzip_limit, encode_bounded_frame, resolve_library_extension,
    token_count_check_status, token_count_resolve_encoding, validate_archive_inspect_params,
    validate_archive_manifest_and_inventory, validate_archive_member_entry,
    validate_archive_self_check, validate_duplicate_request, validate_executable_self_check,
    validate_host_target, validate_library_manifest, validate_library_params,
    validate_pin_identity, validate_worker_envelope,
};
use crate::budget::{charge_cuts_bytes, validate_pending_actor_tools, BudgetSnapshotInput};
use crate::budget_ops::{
    validate_actor_batch_set, validate_bind_attempt_observer, validate_bind_frontier_observer,
    validate_narrow_limits_pristine, validate_prepare_actor_prefix, validate_restore_invoice,
    validate_restore_model_account, validate_restore_pending_frontier,
    validate_restore_replay_snapshot, validate_restore_shared_account,
    validate_restore_spent_prefix, validate_restore_tool_account,
};
use crate::budget_state::{parse_active_tasks, BudgetState};
use crate::clock_delivery::{
    canonicalize_terminal_payload, clock_at_monotonic_ms, clock_now_ms, compute_clock_stamps,
    resolve_principal_key, terminal_persistence_identity, validate_terminal_identity,
    TerminalDeliveryState,
};
use crate::direct_stream;
use crate::events::{
    assert_registered_event_types, bootstrap_sets, check_build_event, check_build_push_frame,
    evaluate_violation, extract_types_and_assert, is_registered, is_registered_phase, registry,
    require_registered_event, validate_custom_schema_tags, validate_event_tags,
    validate_event_value, validate_push_frame_tags, validate_push_frame_value,
};
use crate::fair_lane::FairLaneState;
use crate::frontier::{
    charge_cut_bytes, validate_frontier, validate_frontier_relationships,
    validate_recovery_transition, validate_shared_account, validate_snapshot,
};
use crate::limits::{
    count_tool_calls, evaluate_admit_tool, evaluate_local_limit_reason, execution_deadline_unix_ms,
    narrow_limits_maps, validate_execution_limits, with_run_deadline,
};
use crate::native_controllers;
use crate::native_protocol::{
    approval_proof, checkpoint_state_digest, reconciled_tool_observations, valid_ack_budget,
    validate_approval_request_frame, validate_budget, validate_checkpoint_account_identity,
    validate_checkpoint_state_identity, validate_model_content, validate_model_control_request,
    validate_model_dispatch_headers, validate_model_pricing, validate_progress_limits,
    validate_round_identity, validate_run_configuration, validate_terminal_committed_schema,
    validate_terminal_retry_schema, validate_text_delta_frame, validate_tool_order_plan,
    validate_tool_request_frame, validate_usage_summary,
};
use crate::policy::{
    apply_headless_personal_defaults, apply_profile, get_profile, list_profiles,
    personal_capabilities_json, profiles_load_from_dir, resolve_personal_flag,
    resolve_profile_name,
};
use crate::progress::{
    counted_result_evidence, evaluate_nonretryable_failure_signature, tool_calls_signature,
    tool_result_evidence, visible_result_evidence, ProgressLedgerState,
};
use crate::push::{
    bridge_request_authorized, bridge_token, is_loopback_peer, prepare_push_publication,
    require_owner_user_id, resolve_push_budget, resolve_push_event_queue_capacity,
    strip_internal_frame_keys,
};
use crate::push_bus::{select_push_bus_backend, PushBusState};
use crate::push_front_door::FrontDoorState;
use crate::push_hub::PushHubState;
use crate::run_contract::{
    apply_storage_free_runtime_policy, build_agent_config, project_agent_event_evidence,
    project_agent_evidence, project_agent_result, resolve_tool_selection, run_contract_constants,
};
use crate::runtime_helpers::{
    abort_signal_evaluate_sweep, abort_signal_plan_plant, build_direct_stream_error_sse,
    build_poll_extras, build_retention_stats, evaluate_stall_reap, validate_checkpoint_disposition,
    validate_checkpoint_frame, validate_client_init, validate_positive_user_id,
    validate_progress_observation, validate_progress_request_frame, validate_round_request_frame,
    validate_round_settlement_frame, validate_terminal_frame, AdmissionLedger, AdmissionLedgerMap,
};
use crate::session::{
    active_session_snapshots, execution_outcome_for_task, reconcile_overdue_sessions,
    ExecutionPhase, SessionState,
};
use crate::task_runtime::{
    aggregate_runtime_stats, bounded_runtime_limit, build_terminal_event,
    compute_event_window_update, epoch_ms, is_terminal_reclaimable, persistence_failure_detail,
    resolve_retention_budget, resolve_terminal_status, retained_since, select_capacity_victims,
    select_ttl_expired, validate_custom_fields, TaskRuntimeIndex,
};
use crate::worker_pool::{worker_input_plan_write, worker_pump_classify_frame, WorkerPoolState};
use crate::{CoreError, VERSION};

/// Stateful per-daemon session/lane/admission/budget/runtime/push store (handles dropped via `*_drop`).
#[derive(Debug, Default)]
pub struct RpcState {
    next_handle: u64,
    sessions: HashMap<u64, SessionState>,
    fair_lanes: HashMap<u64, FairLaneState>,
    admissions: AdmissionLedgerMap,
    budgets: HashMap<u64, BudgetState>,
    task_runtimes: HashMap<u64, TaskRuntimeIndex>,
    push_hubs: HashMap<u64, PushHubState>,
    front_doors: HashMap<u64, FrontDoorState>,
    push_buses: HashMap<u64, PushBusState>,
    worker_pools: HashMap<u64, WorkerPoolState>,
    terminal_deliveries: HashMap<u64, TerminalDeliveryState>,
}

impl RpcState {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            sessions: HashMap::new(),
            fair_lanes: HashMap::new(),
            admissions: HashMap::new(),
            budgets: HashMap::new(),
            task_runtimes: HashMap::new(),
            push_hubs: HashMap::new(),
            front_doors: HashMap::new(),
            push_buses: HashMap::new(),
            worker_pools: HashMap::new(),
            terminal_deliveries: HashMap::new(),
        }
    }

    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle += 1;
        h
    }
}

fn as_obj(v: &Value) -> &Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    v.as_object().unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn bool_field(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn i64_field(obj: &Map<String, Value>, key: &str, default: i64) -> i64 {
    obj.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn u64_field(obj: &Map<String, Value>, key: &str, default: u64) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn f64_field(obj: &Map<String, Value>, key: &str, default: f64) -> f64 {
    obj.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn parse_tag_tuples(val: Option<&Value>) -> Vec<(String, String, String)> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let a = row.as_array()?;
                    if a.len() >= 3 {
                        Some((
                            a[0].as_str()?.to_owned(),
                            a[1].as_str()?.to_owned(),
                            a[2].as_str()?.to_owned(),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> Result<Value, CoreError> {
    let p = as_obj(payload);
    match op {
        "version" => Ok(json!({
            "crate": "tofu-agent-core",
            "version": VERSION,
            "capabilities": [
                "events", "run_contract", "policy", "progress",
                "limits", "frontier", "budget", "session",
                "clock_delivery", "task_runtime", "push", "native_protocol"
            ],
        })),

        // ── Events ────────────────────────────────────────────────────
        "events_registry_document" => Ok(registry().raw_document.clone()),
        "events_to_capabilities" => Ok(registry().capabilities_dict.clone()),
        "events_is_registered" => Ok(Value::Bool(is_registered(str_field(p, "type")))),
        "events_is_registered_phase" => Ok(Value::Bool(is_registered_phase(str_field(p, "phase")))),
        "events_validate" => {
            if let Some(ev) = p.get("event") {
                Ok(json!(validate_event_value(ev)))
            } else {
                let fields = parse_tag_tuples(p.get("fields"));
                Ok(json!(validate_event_tags(
                    opt_str_field(p, "type"),
                    &fields
                )))
            }
        }
        "events_validate_push_frame" => {
            if let Some(frame) = p.get("frame") {
                Ok(json!(validate_push_frame_value(frame)))
            } else {
                let fields = parse_tag_tuples(p.get("fields"));
                Ok(json!(validate_push_frame_tags(
                    opt_str_field(p, "type"),
                    &fields
                )))
            }
        }
        "events_validate_custom_schema" => {
            let schema_fields = p
                .get("schema")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let fields = parse_tag_tuples(p.get("fields"));
            Ok(json!(validate_custom_schema_tags(
                &schema_fields,
                &fields,
                bool_field(p, "is_push", false)
            )))
        }
        "events_check_build" => {
            let fields = parse_tag_tuples(p.get("fields"));
            let (registered, stamp_emitted_at, unreg, schema_v) = check_build_event(
                str_field(p, "type"),
                &fields,
                bool_field(p, "has_emitted_at", false),
            );
            Ok(json!({
                "registered": registered,
                "stamp_emitted_at": stamp_emitted_at,
                "unregistered_violations": unreg,
                "schema_violations": schema_v,
            }))
        }
        "events_check_build_push_frame" => {
            let fields = parse_tag_tuples(p.get("fields"));
            let (declared, violations) = check_build_push_frame(str_field(p, "type"), &fields);
            Ok(json!({
                "declared": declared,
                "violations": violations,
            }))
        }
        "events_assert_registered" => {
            let types = parse_string_vec(p.get("types"));
            assert_registered_event_types(&types, str_field(p, "consumer"))?;
            Ok(Value::Bool(true))
        }
        "events_require_registered" => {
            let ty = opt_str_field(p, "type");
            let repr = str_field(p, "raw_type_repr");
            require_registered_event(ty, repr)?;
            Ok(Value::Bool(true))
        }

        // ── Policy (personal_scope + profiles) ───────────────────────
        "policy_personal_capabilities" => Ok(personal_capabilities_json()),
        "policy_apply_headless_defaults" => {
            let cfg = p
                .get("cfg")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let (out, filled) = apply_headless_personal_defaults(&cfg);
            Ok(json!({ "cfg": out, "filled": filled }))
        }
        "policy_resolve_personal_flag" => {
            let cfg = p.get("cfg").and_then(Value::as_object);
            Ok(Value::Bool(resolve_personal_flag(cfg, str_field(p, "key"))))
        }
        "policy_list_profiles" => {
            let fp = p.get("file_profiles").and_then(Value::as_object);
            Ok(Value::Object(list_profiles(fp)))
        }
        "policy_get_profile" => {
            let fp = p.get("file_profiles").and_then(Value::as_object);
            let (prof, known) = get_profile(str_field(p, "name"), fp);
            Ok(json!({ "profile": prof, "known": known }))
        }
        "policy_resolve_profile_name" => {
            let cfg = p.get("cfg").and_then(Value::as_object);
            Ok(Value::String(resolve_profile_name(cfg)))
        }
        "policy_apply_profile" => {
            let cfg = p.get("cfg").and_then(Value::as_object);
            let fp = p.get("file_profiles").and_then(Value::as_object);
            let (effective, name, filled, known) = apply_profile(cfg, fp);
            Ok(json!({
                "effective": effective,
                "name": name,
                "filled": filled,
                "known": known,
            }))
        }

        // ── Run contract ─────────────────────────────────────────────
        "run_resolve_tool_selection" => {
            let tools = p.get("tools").unwrap_or(&Value::Null);
            let selected = resolve_tool_selection(tools, opt_str_field(p, "py_type_name"))?;
            Ok(Value::Object(selected))
        }
        "run_build_agent_config" => {
            let cfg = build_agent_config(
                str_field(p, "model_id"),
                p.get("raw_config").and_then(Value::as_object),
                p.get("capabilities_legacy").and_then(Value::as_object),
                opt_str_field(p, "tools_type_name"),
            )?;
            Ok(Value::Object(cfg))
        }
        "run_apply_storage_free_policy" => {
            let cfg = p
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(apply_storage_free_runtime_policy(&cfg)))
        }
        "run_project_event_evidence" => {
            let ev = p.get("event").unwrap_or(&Value::Null);
            Ok(project_agent_event_evidence(ev))
        }
        "run_project_result" => {
            let task = p
                .get("task")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let res = project_agent_result(
                &task,
                str_field(p, "model"),
                str_field(p, "run_id"),
                i64_field(p, "created", 0),
                p.get("finish_reason").unwrap_or(&Value::Null),
                str_field(p, "byo_provider_id"),
                str_field(p, "provider_id"),
            );
            Ok(Value::Object(res))
        }
        "run_project_evidence" => {
            let task = p
                .get("task")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let res = project_agent_evidence(
                &task,
                str_field(p, "model"),
                str_field(p, "requested_id"),
                str_field(p, "provider_id"),
                p.get("usage_accounting")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                p.get("orchestration_decisions")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            );
            Ok(res)
        }

        // ── Progress ledger & evidence ───────────────────────────────
        "progress_tool_calls_signature" => {
            let calls = p
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(tool_calls_signature(&calls)))
        }
        "progress_visible_result_evidence" => {
            let val = p.get("result").unwrap_or(&Value::Null);
            Ok(Value::String(visible_result_evidence(val)))
        }
        "progress_tool_result_evidence" => {
            let call = p
                .get("call")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let val = p.get("result").unwrap_or(&Value::Null);
            Ok(Value::String(tool_result_evidence(&call, val)))
        }
        "progress_counted_result_evidence" => {
            let counts = p
                .get("counts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!(counted_result_evidence(&counts)))
        }
        "progress_nonretryable_failure_signature" => {
            let sig = evaluate_nonretryable_failure_signature(p);
            Ok(sig.map(Value::String).unwrap_or(Value::Null))
        }
        "progress_ledger_from_snapshot" => {
            let snap = p.get("snapshot").unwrap_or(&Value::Null);
            let ledger = ProgressLedgerState::from_snapshot(snap)?;
            Ok(ledger.snapshot())
        }
        "progress_ledger_observe" => {
            let mut ledger =
                ProgressLedgerState::from_live_fields(p.get("state").unwrap_or(&Value::Null))?;
            let calls = p
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let ev_ids = parse_string_vec(p.get("evidence_ids"));
            let verdict = ledger.observe(
                &calls,
                str_field(p, "world_version"),
                &ev_ids,
                str_field(p, "verification"),
                bool_field(p, "evidence_complete", false),
            );
            Ok(json!({
                "state": ledger.snapshot(),
                "verdict": verdict,
            }))
        }
        "progress_ledger_observe_failures" => {
            let mut ledger =
                ProgressLedgerState::from_live_fields(p.get("state").unwrap_or(&Value::Null))?;
            let sigs = parse_string_vec(p.get("failure_signatures"));
            let verdict = ledger.observe_nonretryable_failures(&sigs);
            Ok(json!({
                "state": ledger.snapshot(),
                "verdict": verdict,
            }))
        }

        // ── Limits & Frontier & Budget ───────────────────────────────
        "limits_validate" => {
            validate_execution_limits(p.get("limits").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "limits_with_run_deadline" => with_run_deadline(
            p.get("limits").unwrap_or(&Value::Null),
            p.get("deadline").unwrap_or(&Value::Null),
        ),
        "limits_evaluate_local_reason" => {
            let res = evaluate_local_limit_reason(
                p.get("limits").unwrap_or(&Value::Null),
                u64_field(p, "usage_total_tokens", 0),
                u64_field(p, "tool_calls_admitted", 0),
                u64_field(p, "pending_tools", 0),
                f64_field(p, "now_s", 0.0),
            );
            Ok(res
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        }
        "limits_count_tool_calls" => {
            let rounds = p
                .get("tool_rounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::from(count_tool_calls(&rounds)))
        }
        "limits_deadline_unix_ms" => {
            let ms = execution_deadline_unix_ms(
                p.get("task_limits").unwrap_or(&Value::Null),
                p.get("tree_limits").unwrap_or(&Value::Null),
            )?;
            Ok(ms.map(Value::from).unwrap_or(Value::Null))
        }
        "limits_narrow" => {
            let cur = p
                .get("current")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let inc = p
                .get("incoming")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(narrow_limits_maps(&cur, &inc))
        }
        "frontier_validate_snapshot" => validate_snapshot(p.get("value").unwrap_or(&Value::Null)),
        "frontier_validate" => validate_frontier(p.get("value").unwrap_or(&Value::Null)),
        "frontier_validate_relationships" => {
            let obj = p
                .get("value")
                .and_then(Value::as_object)
                .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
            validate_frontier_relationships(obj)?;
            Ok(Value::Bool(true))
        }
        "frontier_validate_recovery_transition" => {
            validate_recovery_transition(
                p.get("previous").unwrap_or(&Value::Null),
                p.get("current").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "frontier_validate_shared_account" => {
            validate_shared_account(p.get("value").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "frontier_charge_cut" => {
            let rem = charge_cut_bytes(
                p.get("cut").unwrap_or(&Value::Null),
                i64_field(p, "remaining", 0),
            )?;
            Ok(Value::from(rem))
        }
        "frontier_charge_cuts" => {
            let cuts = p
                .get("cuts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let rem = charge_cuts_bytes(&cuts, i64_field(p, "remaining", 0))?;
            Ok(Value::from(rem))
        }
        "budget_consumption" => {
            let b = resolve_budget_snapshot(state, p)?;
            let (t, c) = b.consumption();
            Ok(json!({ "tokens": t, "tool_calls": c, "complete": b.actuals_complete() }))
        }
        "budget_is_live_descendant" => {
            let b = resolve_budget_snapshot(state, p)?;
            Ok(Value::Bool(b.is_live_descendant(str_field(p, "child_id"))))
        }
        "budget_reason" => {
            let b = resolve_budget_snapshot(state, p)?;
            let r = b.reason(u64_field(p, "pending_tools", 0), f64_field(p, "now_s", 0.0));
            Ok(r.map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        }
        "budget_validate_child_parent" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.validate_child_parent(str_field(p, "parent_id"), f64_field(p, "now_s", 0.0))?;
            Ok(Value::Bool(true))
        }
        "budget_allowance_snapshot" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.allowance_snapshot(
                str_field(p, "task_id"),
                p.get("task_limits").unwrap_or(&Value::Null),
                u64_field(p, "caller_usage_tokens", 0),
                bool_field(p, "caller_actuals_complete", true),
                u64_field(p, "control_tool_calls_for_task", 0),
                f64_field(p, "now_s", 0.0),
            )
        }
        "budget_evaluate_reserve_model" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.evaluate_reserve_model(
                str_field(p, "task_id"),
                str_field(p, "task_status"),
                p.get("task_limits").and_then(Value::as_object),
                u64_field(p, "task_usage_tokens", 0),
                bool_field(p, "task_actuals_complete", true),
                bool_field(p, "task_checkpoint_complete", true),
                bool_field(p, "cancelled", false),
                u64_field(p, "input_tokens", 0),
                u64_field(p, "max_output_tokens", 0),
                u64_field(p, "minimum_output_tokens", 1),
                p.get("external_allowance").and_then(Value::as_u64),
                f64_field(p, "now_s", 0.0),
            )
        }
        "budget_validate_model_dispatch" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.validate_model_dispatch(
                str_field(p, "task_id"),
                str_field(p, "task_status"),
                p.get("task_limits").and_then(Value::as_object),
                u64_field(p, "task_usage_tokens", 0),
                bool_field(p, "task_actuals_complete", true),
                bool_field(p, "task_checkpoint_complete", true),
                bool_field(p, "cancelled", false),
                f64_field(p, "now_s", 0.0),
            )?;
            Ok(Value::Bool(true))
        }
        "budget_evaluate_reserve_tool" => {
            let b = resolve_budget_snapshot(state, p)?;
            let r =
                b.evaluate_reserve_tool(opt_str_field(p, "control_id"), f64_field(p, "now_s", 0.0));
            Ok(r.map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        }
        "budget_continuity_snapshot" => {
            if p.contains_key("handle") {
                let bs = get_budget(state, p)?;
                let active_opt = parse_active_tasks(p.get("active_tasks"));
                let mut snap = bs
                    .to_snapshot_input(active_opt.as_ref())
                    .continuity_snapshot();
                if let Some(obj) = snap.as_object_mut() {
                    let attempts: Vec<Value> = bs.tool_attempts.values().cloned().collect();
                    obj.insert("pending_tool_attempts".into(), Value::Array(attempts));
                }
                Ok(snap)
            } else {
                let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
                Ok(b.continuity_snapshot())
            }
        }
        "budget_build_replay_snapshot" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.build_replay_snapshot(
                i64_field(p, "owner", 0),
                bool_field(p, "participant_known", true),
            )
        }
        "budget_build_shared_account" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.build_shared_account(
                i64_field(p, "owner", 0),
                u64_field(p, "task_usage_tokens", 0),
                p.get("counter_policy").unwrap_or(&Value::Null),
            )
        }
        "budget_build_actor_account" => {
            let b = resolve_budget_snapshot(state, p)?;
            b.build_actor_account(
                i64_field(p, "owner", 0),
                str_field(p, "actor_task_id"),
                u64_field(p, "caller_usage_tokens", 0),
                p.get("counter_policy").unwrap_or(&Value::Null),
            )
        }
        "budget_build_frontier" => {
            if p.contains_key("handle") {
                let bs = get_budget(state, p)?;
                let active_opt = parse_active_tasks(p.get("active_tasks"));
                let active = active_opt.as_ref().unwrap_or(&bs.active_cache);
                bs.capture_frontier_explicit(
                    active,
                    p.get("version").unwrap_or(&Value::Null),
                    p.get("reason").unwrap_or(&Value::Null),
                    p.get("actor_rebinding"),
                )
            } else {
                let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
                b.build_frontier(
                    u64_field(p, "version", 0),
                    str_field(p, "reason"),
                    i64_field(p, "owner", 0),
                    bool_field(p, "root_known", true),
                    p.get("pending_actors").and_then(Value::as_object),
                    opt_str_field(p, "replayed_source_root"),
                    p.get("replayed_source_version").and_then(Value::as_u64),
                    p.get("actor_rebinding"),
                )
            }
        }
        "budget_validate_pending_actor_tools" => validate_pending_actor_tools(
            p.get("state").unwrap_or(&Value::Null),
            p.get("current").unwrap_or(&Value::Null),
            p.get("prefix").unwrap_or(&Value::Null),
            str_field(p, "source_root_task_id"),
            p.get("count").unwrap_or(&Value::Null),
        ),

        // ── ExecutionSession stateful FSM ────────────────────────────
        "session_new" => {
            let ds = p.get("deadline_seconds").and_then(Value::as_f64);
            let s = SessionState::new(
                str_field(p, "execution_id"),
                str_field(p, "kind"),
                i64_field(p, "owner_user_id", 0),
                str_field(p, "request_id"),
                ds,
                f64_field(p, "now_monotonic", 0.0),
            )?;
            let kind = s.kind.clone();
            let request_id = s.request_id.clone();
            let deadline_monotonic = s.deadline_monotonic;
            let handle = state.alloc_handle();
            state.sessions.insert(handle, s);
            Ok(json!({
                "handle": handle,
                "kind": kind,
                "request_id": request_id,
                "deadline_monotonic": deadline_monotonic,
            }))
        }
        "session_drop" => {
            let handle = u64_field(p, "handle", 0);
            state.sessions.remove(&handle);
            Ok(Value::Bool(true))
        }
        "session_state" => {
            let s = get_session(state, p)?;
            Ok(json!({
                "phase": s.phase.as_str(),
                "dispatch_started": s.dispatch_started,
                "cancel_requested": s.cancel_requested,
                "is_terminal": s.terminal_receipt.is_some(),
            }))
        }
        "session_advance" => {
            let target = ExecutionPhase::parse(str_field(p, "target"))
                .ok_or_else(|| CoreError::value("invalid execution phase"))?;
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session_mut(state, p)?;
            let (changed, from, to) = s.advance(target, now)?;
            Ok(json!({ "changed": changed, "from": from, "to": to }))
        }
        "session_mark_dispatch_started" => {
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session_mut(state, p)?;
            let (changed, from) = s.mark_dispatch_started(now)?;
            Ok(json!({ "changed": changed, "from": from }))
        }
        "session_heartbeat" => {
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session_mut(state, p)?;
            s.heartbeat(now);
            Ok(Value::Bool(true))
        }
        "session_request_cancel" => {
            let reason = str_field(p, "reason").to_owned();
            let s = get_session_mut(state, p)?;
            Ok(Value::Bool(s.request_cancel(&reason)))
        }
        "session_hold_resource" => {
            let name = str_field(p, "name").to_owned();
            let order = i64_field(p, "release_order", 0);
            let rec = bool_field(p, "recoverable", false);
            let s = get_session_mut(state, p)?;
            s.hold_resource(&name, order, rec)?;
            Ok(Value::Bool(true))
        }
        "session_begin_settle" => {
            let outcome = ExecutionPhase::parse(str_field(p, "outcome"))
                .ok_or_else(|| CoreError::value("execution outcome must be terminal"))?;
            let cause = str_field(p, "cause").to_owned();
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session_mut(state, p)?;
            s.begin_settle(outcome, &cause, now)
        }
        "session_finalize_settle" => {
            let req = ExecutionPhase::parse(str_field(p, "requested_outcome"))
                .ok_or_else(|| CoreError::value("execution outcome must be terminal"))?;
            let cause = str_field(p, "cause").to_owned();
            let dispositions: Vec<(String, String)> = p
                .get("dispositions")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|row| {
                            let arr = row.as_array()?;
                            Some((
                                arr.first()?.as_str()?.to_owned(),
                                arr.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let interrupted = bool_field(p, "interrupted", false);
            let comp_failed = bool_field(p, "completion_failed", false);
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session_mut(state, p)?;
            Ok(s.finalize_settle(req, &cause, dispositions, interrupted, comp_failed, now))
        }
        "session_snapshot" => {
            let now = f64_field(p, "now_monotonic", 0.0);
            let s = get_session(state, p)?;
            Ok(s.snapshot(now))
        }
        "session_outcome_for_task" => Ok(Value::String(
            execution_outcome_for_task(
                str_field(p, "status"),
                str_field(p, "finish_reason"),
                bool_field(p, "has_event_error", false),
            )
            .to_owned(),
        )),

        // ── Clock, TerminalDelivery, Principal ───────────────────────
        "clock_now_ms" => Ok(Value::from(clock_now_ms(
            i64_field(p, "origin_at_ms", 0),
            i64_field(p, "origin_monotonic_ns", 0) as i128,
            i64_field(p, "now_monotonic_ns", 0) as i128,
        ))),
        "clock_at_monotonic_ms" => Ok(Value::from(clock_at_monotonic_ms(
            i64_field(p, "origin_at_ms", 0),
            i64_field(p, "origin_monotonic_ns", 0) as i128,
            f64_field(p, "monotonic_seconds", 0.0),
        ))),
        "clock_stamp_event" => {
            let stamps = compute_clock_stamps(
                i64_field(p, "origin_at_ms", 0),
                i64_field(p, "origin_monotonic_ns", 0) as i128,
                str_field(p, "clock_id"),
                i64_field(p, "now_monotonic_ns", 0) as i128,
                opt_str_field(p, "task_id"),
                opt_str_field(p, "task_attempt_id"),
                opt_str_field(p, "event_task_id"),
                opt_str_field(p, "event_attempt_id"),
                opt_str_field(p, "event_type"),
                bool_field(p, "has_execution_at_ms", false),
            );
            Ok(stamps.unwrap_or(Value::Null))
        }
        "terminal_validate_identity" => {
            validate_terminal_identity(
                str_field(p, "expected_task_id"),
                i64_field(p, "expected_owner_user_id", 0),
                opt_str_field(p, "actual_task_id"),
                p.get("actual_owner_user_id")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64),
            )?;
            Ok(Value::Bool(true))
        }
        "terminal_persistence_identity" => Ok(terminal_persistence_identity(
            str_field(p, "status"),
            i64_field(p, "content_epoch", 0),
            str_field(p, "content"),
        )),
        "terminal_canonicalize_payload" => {
            canonicalize_terminal_payload(p.get("value").unwrap_or(&Value::Null))
        }
        "principal_key" => Ok(Value::String(resolve_principal_key(
            p.get("owner_user_id"),
            opt_str_field(p, "key_id"),
            opt_str_field(p, "remote_addr"),
        ))),

        // ── TaskRuntime policies & windowing ─────────────────────────
        "task_runtime_retention_budget" => Ok(resolve_retention_budget(
            i64_field(p, "registry_capacity", 64),
            i64_field(p, "active_task_capacity", 4),
            opt_str_field(p, "task_cap_env"),
            opt_str_field(p, "event_cap_env"),
            opt_str_field(p, "replay_mib_env"),
            opt_str_field(p, "event_max_mib_env"),
        )),
        "task_runtime_bounded_limit" => Ok(Value::from(bounded_runtime_limit(
            p.get("value"),
            i64_field(p, "policy_limit", 1),
        ))),
        "task_runtime_validate_custom_fields" => {
            validate_custom_fields(
                &parse_string_vec(p.get("fields")),
                &parse_string_vec(p.get("remove_fields")),
            )?;
            Ok(Value::Bool(true))
        }
        "task_runtime_epoch_ms" => Ok(epoch_ms(p.get("seconds"))
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "task_runtime_persistence_failure_detail" => Ok(Value::String(persistence_failure_detail(
            str_field(p, "exc_type"),
            str_field(p, "exc_str"),
            opt_str_field(p, "code"),
            p.get("retryable"),
            p.get("retry_after_ms"),
            opt_str_field(p, "operation_id"),
        ))),
        "task_runtime_terminal_reclaimable" => Ok(Value::Bool(is_terminal_reclaimable(
            str_field(p, "status"),
            &parse_string_vec(p.get("terminal_statuses")),
            bool_field(p, "execution_terminalizing", false),
            bool_field(p, "finalize_started_at", false),
            bool_field(p, "terminal_persistence_pending", false),
            bool_field(p, "exit_receipt_pending", false),
            i64_field(p, "active_worker_count", 0),
        ))),
        "task_runtime_retained_since" => Ok(json!(retained_since(
            f64_field(p, "finished_at", 0.0),
            f64_field(p, "created_at", 0.0),
            f64_field(p, "worker_finished_at", 0.0),
        ))),
        "task_runtime_select_capacity_victims" => {
            let candidates = parse_eviction_candidates(p.get("candidates"));
            let (victims, over) = select_capacity_victims(
                &candidates,
                u64_field(p, "current_count", 0) as usize,
                u64_field(p, "max_tasks", 1) as usize,
            );
            Ok(json!({ "victims": victims, "over_capacity": over }))
        }
        "task_runtime_select_ttl_expired" => {
            let candidates = parse_eviction_candidates(p.get("candidates"));
            let expired = select_ttl_expired(
                &candidates,
                f64_field(p, "now", 0.0),
                f64_field(p, "ttl", 0.0),
            );
            Ok(json!(expired))
        }
        "task_runtime_event_window_update" => {
            let sizes: Vec<i64> = p
                .get("retained_sizes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            Ok(compute_event_window_update(
                u64_field(p, "existing_len", 0) as usize,
                p.get("last_event_seq").and_then(Value::as_i64),
                i64_field(p, "base_seq", 0),
                i64_field(p, "hinted_next_seq", 0),
                &sizes,
                i64_field(p, "new_event_bytes", 0),
                u64_field(p, "max_events", 1) as usize,
                i64_field(p, "max_event_buffer_bytes", 1),
                i64_field(p, "max_event_bytes", 1),
            ))
        }
        "task_runtime_resolve_terminal_status" => Ok(Value::String(
            resolve_terminal_status(
                bool_field(p, "abort_requested", false),
                bool_field(p, "settled_cancelled", false),
                bool_field(p, "has_envelope", false),
            )
            .to_owned(),
        )),
        "task_runtime_build_terminal_event" => Ok(Value::Object(build_terminal_event(
            p.get("terminal_event_fields").and_then(Value::as_object),
            str_field(p, "terminal_event_type"),
            str_field(p, "final_status"),
            p.get("worker_observation").and_then(Value::as_object),
            p.get("envelope"),
            p.get("quality"),
            p.get("result"),
        ))),
        "task_runtime_stats" => Ok(aggregate_runtime_stats(
            str_field(p, "kind"),
            &parse_string_vec(p.get("statuses")),
        )),

        // ── Push policy, routing, front-door auth ────────────────────
        "push_resolve_budget" => Ok(resolve_push_budget(
            i64_field(p, "registry_capacity", 16),
            i64_field(p, "sync_workers", 1),
        )),
        "push_resolve_queue_capacity" => Ok(Value::from(resolve_push_event_queue_capacity(
            opt_str_field(p, "raw_override"),
        ))),
        "push_require_owner_user_id" => Ok(Value::String(require_owner_user_id(
            p.get("user_id").unwrap_or(&Value::Null),
        )?)),
        "push_prepare_publication" => {
            let payload_map = p
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let (lp, frame) = prepare_push_publication(
                str_field(p, "channel"),
                str_field(p, "task_id"),
                &payload_map,
                p.get("user_id").unwrap_or(&Value::Null),
                opt_str_field(p, "latest_value_key"),
            )?;
            Ok(json!({ "listener_payload": lp, "frame": frame }))
        }
        "push_strip_internal_keys" => {
            let frame = p
                .get("frame")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Object(strip_internal_frame_keys(&frame)))
        }
        "push_bridge_token" => Ok(Value::String(bridge_token(str_field(p, "secret_key")))),
        "push_is_loopback" => Ok(Value::Bool(is_loopback_peer(str_field(p, "host")))),
        "push_bridge_authorized" => {
            let presented: Vec<Option<String>> = p
                .get("presented_headers")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            Ok(Value::Bool(bridge_request_authorized(
                &presented,
                str_field(p, "peer_host"),
                str_field(p, "secret_key"),
            )))
        }

        // ── Native stdio protocol validators ─────────────────────────
        "native_valid_ack_budget" => Ok(Value::Bool(
            p.get("profile")
                .and_then(Value::as_object)
                .is_some_and(valid_ack_budget),
        )),
        "native_validate_budget" => {
            validate_budget(
                p.get("binary_bytes").unwrap_or(&Value::Null),
                p.get("configuration_bytes").unwrap_or(&Value::Null),
                p.get("frame_bytes").unwrap_or(&Value::Null),
                p.get("shutdown_seconds").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_progress_limits" => {
            validate_progress_limits(
                p.get("no_progress_rounds").unwrap_or(&Value::Null),
                p.get("nonretryable_failure_rounds").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_tool_order" => Ok(Value::Object(validate_tool_order_plan(
            p.get("plan").unwrap_or(&Value::Null),
        )?)),
        "native_checkpoint_state_digest" => Ok(Value::String(checkpoint_state_digest(
            p.get("state").unwrap_or(&Value::Null),
        ))),
        "native_approval_proof" => Ok(Value::String(approval_proof(
            p.get("name").unwrap_or(&Value::Null),
            p.get("arguments").unwrap_or(&Value::Null),
            p.get("caller").unwrap_or(&Value::Null),
        ))),
        "native_reconciled_tool_observations" => reconciled_tool_observations(
            p.get("state").unwrap_or(&Value::Null),
            p.get("result").unwrap_or(&Value::Null),
        ),
        "native_validate_usage_summary" => {
            validate_usage_summary(p.get("summary").unwrap_or(&Value::Null))
        }
        "native_validate_model_content" => {
            validate_model_content(p.get("content").unwrap_or(&Value::Null))
        }
        "native_validate_terminal_retry_schema" => Ok(Value::Bool(validate_terminal_retry_schema(
            p.get("frame").unwrap_or(&Value::Null),
        ))),
        "native_validate_terminal_committed_schema" => Ok(Value::Bool(
            validate_terminal_committed_schema(p.get("frame").unwrap_or(&Value::Null)),
        )),
        "native_validate_model_dispatch_headers" => {
            validate_model_dispatch_headers(p.get("values").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "native_validate_model_pricing" => {
            validate_model_pricing(p.get("values").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "native_validate_approval_request" => {
            let tools = p
                .get("tools")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let pending_ids: HashSet<String> = parse_string_vec(p.get("pending_call_ids"))
                .into_iter()
                .collect();
            let proof = validate_approval_request_frame(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "protocol_version"),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
                str_field(p, "epoch"),
                u64_field(p, "ordinal", 0),
                &tools,
                &pending_ids,
                u64_field(p, "pending_count", 0) as usize,
                u64_field(p, "pending_bytes", 0) as usize,
                u64_field(p, "max_receipts", 0) as usize,
                u64_field(p, "max_identity_bytes", 0) as usize,
            )?;
            Ok(Value::String(proof))
        }
        "native_validate_checkpoint_state_identity" => {
            validate_checkpoint_state_identity(
                p.get("state").unwrap_or(&Value::Null),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
                str_field(p, "epoch"),
                str_field(p, "binding"),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_checkpoint_account_identity" => {
            validate_checkpoint_account_identity(
                p.get("account").unwrap_or(&Value::Null),
                bool_field(p, "actor_usage", false),
                str_field(p, "task_id"),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_round_identity" => {
            let round = validate_round_identity(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "protocol_version"),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
            )?;
            Ok(Value::from(round))
        }
        "native_validate_model_control_request" => {
            let pending = p
                .get("pending_tuple")
                .and_then(Value::as_array)
                .and_then(|a| {
                    if a.len() == 4 {
                        Some((
                            a[0].as_u64()?,
                            a[1].as_u64()?,
                            a[2].as_u64()?,
                            a[3].as_u64()?,
                        ))
                    } else {
                        None
                    }
                });
            validate_model_control_request(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "protocol_version"),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
                bool_field(p, "unbounded_ack", false),
                pending,
                u64_field(p, "next_ordinal", 1),
            )
        }
        "native_validate_text_delta" => {
            let (seq, bytes) = validate_text_delta_frame(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "protocol_version"),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
                u64_field(p, "last_sequence", 0),
                u64_field(p, "accumulated_bytes", 0),
                p.get("byte_limit").and_then(Value::as_u64),
            )?;
            Ok(json!({ "sequence": seq, "bytes": bytes }))
        }
        "native_validate_tool_request" => {
            let handlers: HashSet<String> = parse_string_vec(p.get("handler_names"))
                .into_iter()
                .collect();
            let parallel: HashSet<String> = parse_string_vec(p.get("parallel_names"))
                .into_iter()
                .collect();
            validate_tool_request_frame(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "protocol_version"),
                u64_field(p, "owner", 0),
                str_field(p, "task_id"),
                &handlers,
                &parallel,
                bool_field(p, "concurrent", false),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_run_configuration" => validate_run_configuration(p),

        // ── Extended Budget ops (restoration, observer binding, actor batch) ──
        "budget_validate_bind_frontier_observer" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_bind_frontier_observer(
                &b,
                bool_field(p, "observer_callable", false),
                bool_field(p, "has_rebind_observer", false),
                bool_field(p, "rebind_observer_callable", false),
                p.get("rebind_bytes"),
            )?;
            Ok(Value::Bool(true))
        }
        "budget_validate_bind_attempt_observer" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_bind_attempt_observer(&b, p)?;
            Ok(Value::Bool(true))
        }
        "budget_validate_restore_model_account" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_model_account(
                &b,
                str_field(p, "root_task_id"),
                p.get("consumed_tokens").unwrap_or(&Value::Null),
                p.get("last_attempt_ordinal").unwrap_or(&Value::Null),
                p.get("usage_complete").unwrap_or(&Value::Null),
            )
        }
        "budget_validate_restore_tool_account" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_tool_account(
                &b,
                str_field(p, "root_task_id"),
                p.get("last_tool_ordinal").unwrap_or(&Value::Null),
                p.get("last_reservation_ordinal").unwrap_or(&Value::Null),
                bool_field(p, "has_tool_res_observer", false),
            )
        }
        "budget_validate_restore_spent_prefix" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_spent_prefix(
                &b,
                p.get("snapshot").unwrap_or(&Value::Null),
                p.get("existing_replayed"),
                u64_field(p, "displayed", 0),
                bool_field(p, "known", false),
                bool_field(p, "usage_matches_ckpt", false),
            )
        }
        "budget_validate_restore_replay_snapshot" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_replay_snapshot(
                &b,
                p.get("snapshot").unwrap_or(&Value::Null),
                p.get("existing_replayed"),
                p.get("owner").and_then(Value::as_u64),
                bool_field(p, "is_owned_root", false),
                u64_field(p, "displayed", 0),
                bool_field(p, "known", false),
                bool_field(p, "usage_matches_ckpt", false),
            )
        }
        "budget_validate_restore_shared_account" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_shared_account(
                &b,
                p.get("snapshot").unwrap_or(&Value::Null),
                p.get("owner").and_then(Value::as_u64),
                bool_field(p, "is_owned_root", false),
                p.get("counter_policy").unwrap_or(&Value::Null),
                u64_field(p, "display_tokens", 0),
                bool_field(p, "display_complete", false),
                bool_field(p, "has_checkpoint_usage", false),
                bool_field(p, "checkpoint_usage_is_dict", false),
                bool_field(p, "usage_matches_ckpt", false),
            )
        }
        "budget_validate_restore_invoice" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            let existing = p
                .get("existing_invoice")
                .and_then(Value::as_array)
                .and_then(|a| {
                    if a.len() == 2 {
                        Some((a[0].as_u64()?, a[1].as_u64()?))
                    } else {
                        None
                    }
                });
            validate_restore_invoice(
                &b,
                p.get("root_tokens").unwrap_or(&Value::Null),
                p.get("total_tokens").unwrap_or(&Value::Null),
                bool_field(p, "is_owned_root", false),
                bool_field(p, "usage_matches_ckpt", false),
                u64_field(p, "observed", 0),
                bool_field(p, "complete", false),
                existing,
            )
        }
        "budget_validate_narrow_limits_pristine" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_narrow_limits_pristine(&b)?;
            Ok(Value::Bool(true))
        }
        "budget_validate_restore_pending_frontier" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_restore_pending_frontier(
                &b,
                p.get("frontier").unwrap_or(&Value::Null),
                p.get("existing_frontier"),
                p.get("existing_replayed"),
                str_field(p, "task_id"),
                u64_field(p, "owner", 0),
                u64_field(p, "displayed", 0),
                bool_field(p, "known", false),
                bool_field(p, "usage_matches_ckpt", false),
            )
        }
        "budget_validate_prepare_actor_prefix" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_prepare_actor_prefix(&b, p)
        }
        "budget_validate_actor_batch_set" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            validate_actor_batch_set(
                &b,
                &parse_string_vec(p.get("identities")),
                &parse_string_vec(p.get("sources")),
                &parse_string_vec(p.get("expected_sources")),
                bool_field(p, "all_already_bound", false),
                bool_field(p, "any_already_bound", false),
                u64_field(p, "snapshot_tokens", 0),
                u64_field(p, "snapshot_tool_calls", 0),
                u64_field(p, "snapshot_model_ordinal", 0),
                u64_field(p, "snapshot_tool_ordinal", 0),
                u64_field(p, "sum_prefix_tokens", 0),
            )?;
            Ok(Value::Bool(true))
        }

        // ── FairWorkLane stateful owner-fair scheduler ───────────────
        "fair_lane_new" => {
            let lane = FairLaneState::new(
                i64_field(p, "max_workers", 0),
                i64_field(p, "queue_capacity", 0),
                f64_field(p, "idle_seconds", 0.0),
            )?;
            let handle = state.alloc_handle();
            state.fair_lanes.insert(handle, lane);
            Ok(json!({ "handle": handle }))
        }
        "fair_lane_drop" => {
            state.fair_lanes.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "fair_lane_submit" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.submit(
                str_field(p, "job_id"),
                str_field(p, "owner_key"),
                bool_field(p, "front_of_owner_queue", false),
                f64_field(p, "queued_at", 0.0),
            )?;
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_rollback" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.rollback_submit(str_field(p, "job_id"));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_cancel" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.cancel_task(str_field(p, "job_id"));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_forget_cancelled" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.forget_cancelled(str_field(p, "job_id"));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_pop_next" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.pop_next())
        }
        "fair_lane_worker_poll" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let after_timeout = bool_field(p, "after_timeout", false);
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.worker_poll(threads, after_timeout))
        }
        "fair_lane_mark_started" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.mark_started(str_field(p, "job_id"), bool_field(p, "accepted", false));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_mark_finished" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.mark_finished(str_field(p, "job_id"));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_record_retirement" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.record_retirement();
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_shutdown" => {
            let threads = u64_field(p, "resident_threads", 0) as usize;
            let lane = get_fair_lane_mut(state, p)?;
            let res = lane.shutdown(bool_field(p, "cancel_pending", false));
            Ok(lane.attach_publish_and_desired(res, threads))
        }
        "fair_lane_state" => {
            let lane = get_fair_lane(state, p)?;
            let threads = u64_field(p, "resident_threads", 0) as usize;
            Ok(json!({
                "pending_count": lane.pending_count(),
                "shutdown": lane.is_shutdown(),
                "desired_workers": lane.desired_workers(),
                "should_retire_idle": lane.should_retire_idle(threads),
                "publish": lane.publish_state(threads),
            }))
        }
        "fair_lane_snapshot" => {
            let lane = get_fair_lane(state, p)?;
            Ok(lane.snapshot(u64_field(p, "resident_threads", 0) as usize))
        }

        // ── Archive / image / worker envelope policy ─────────────────
        "archive_validate_pin" => {
            validate_pin_identity(
                bool_field(p, "path_is_absolute", false),
                opt_str_field(p, "sha256"),
                opt_str_field(p, "application_version"),
                bool_field(p, "require_version", true),
                str_field(p, "error_message"),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_validate_inspect_params" => {
            validate_archive_inspect_params(
                str_field(p, "image_member"),
                &parse_string_vec(p.get("library_members")),
                bool_field(p, "verify_run", false),
                bool_field(p, "seal_image", false),
                p.get("archive_sha256"),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_validate_manifest" => {
            let records = p
                .get("records")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let metadata = p
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let spec = p
                .get("spec")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let extensions = p
                .get("extensions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            validate_archive_manifest_and_inventory(
                &records,
                &metadata,
                &spec,
                str_field(p, "stdio_contract"),
                &extensions,
                bool_field(p, "seal_image", false),
                str_field(p, "image_member"),
                opt_str_field(p, "application_version"),
            )
        }
        "archive_validate_self_check" => {
            let results = p
                .get("results")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            validate_archive_self_check(&results, p.get("build").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "archive_validate_executable_self_check" => {
            let results = p
                .get("results")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            validate_executable_self_check(
                &results,
                str_field(p, "build_format"),
                str_field(p, "application_version"),
                str_field(p, "stdio_contract"),
                str_field(p, "host_os"),
                opt_str_field(p, "host_arch"),
            )?;
            Ok(Value::Bool(true))
        }
        "worker_validate_envelope" => {
            validate_worker_envelope(
                p.get("value").unwrap_or(&Value::Null),
                str_field(p, "worker_contract"),
                str_field(p, "expected_kind"),
                u64_field(p, "expected_owner", 0),
                u64_field(p, "expected_sequence", 0),
                &parse_string_vec(p.get("extra_keys")),
            )?;
            Ok(Value::Bool(true))
        }
        "worker_build_wire_frame" => Ok(Value::String(build_worker_wire_frame(
            str_field(p, "worker_contract"),
            str_field(p, "kind"),
            u64_field(p, "owner", 0),
            u64_field(p, "sequence", 0),
            p.get("body").filter(|v| !v.is_null()),
        )?)),
        "native_encode_bounded_frame" => Ok(Value::String(encode_bounded_frame(
            p.get("value").unwrap_or(&Value::Null),
            u64_field(p, "limit", 0) as usize,
        )?)),

        // ── AdmissionController token ledger & runtime helpers ───────
        "admission_new" => {
            let handle = state.alloc_handle();
            state.admissions.insert(handle, AdmissionLedger::new());
            Ok(json!({ "handle": handle }))
        }
        "admission_drop" => {
            state.admissions.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "admission_acquire" => {
            let ledger = get_admission_mut(state, p)?;
            Ok(Value::String(
                ledger.acquire(str_field(p, "token").to_owned()),
            ))
        }
        "admission_release" => {
            let ledger = get_admission_mut(state, p)?;
            Ok(Value::Bool(ledger.release(opt_str_field(p, "lease_id"))))
        }
        "admission_validate_resize" => {
            AdmissionLedger::validate_resize(p.get("capacity").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        }
        "admission_snapshot" => {
            let ledger = get_admission(state, p)?;
            Ok(json!({
                "in_flight": ledger.in_flight(),
                "resource_snapshot": ledger.resource_snapshot(),
                "stats": ledger.stats(),
            }))
        }
        "task_runtime_evaluate_stall_reap" => Ok(evaluate_stall_reap(
            f64_field(p, "stall_timeout", 0.0),
            str_field(p, "status"),
            f64_field(p, "updated_at", 0.0),
            f64_field(p, "created_at", 0.0),
            f64_field(p, "now", 0.0),
            str_field(p, "kind"),
            str_field(p, "error_source"),
        )),
        "task_runtime_build_retention_stats" => Ok(build_retention_stats(
            u64_field(p, "tasks_count", 0) as usize,
            u64_field(p, "max_tasks", 1) as usize,
            i64_field(p, "ttl_seconds", 0),
            u64_field(p, "event_count", 0) as usize,
            i64_field(p, "event_retained_bytes", 0),
            u64_field(p, "max_events", 1) as usize,
            i64_field(p, "max_event_buffer_bytes", 1),
            i64_field(p, "max_event_bytes", 1),
        )),
        "task_runtime_build_poll_extras" => Ok(Value::Object(build_poll_extras(
            str_field(p, "task_id"),
            p.get("worker_observation").and_then(Value::as_object),
            p.get("created_at"),
            p.get("updated_at"),
            p.get("finished_at"),
            opt_str_field(p, "request_id"),
            bool_field(p, "terminal", false),
            p.get("artifact_quality"),
        ))),
        "native_validate_progress_request" => {
            validate_progress_request_frame(
                p.get("value").unwrap_or(&Value::Null),
                bool_field(p, "has_pending_round", false),
                bool_field(p, "settled_progress_ready", false),
                i64_field(p, "next_round", 0),
                p.get("settled_round").and_then(Value::as_i64),
                i64_field(p, "last_progress_round", -1),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_progress_observation" => Ok(Value::Object(validate_progress_observation(
            p.get("result").unwrap_or(&Value::Null),
        )?)),
        "native_validate_round_request" => {
            validate_round_request_frame(
                p.get("value").unwrap_or(&Value::Null),
                bool_field(p, "has_pending", false),
                u64_field(p, "next_round", 0),
                bool_field(p, "prepare_history", false),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_round_settlement" => {
            validate_round_settlement_frame(
                p.get("value").unwrap_or(&Value::Null),
                opt_str_field(p, "pending_request_id"),
                p.get("pending_round").and_then(Value::as_u64),
            )?;
            Ok(Value::Bool(true))
        }
        "direct_stream_error_sse" => Ok(Value::String(build_direct_stream_error_sse(
            p.get("envelope").unwrap_or(&Value::Null),
            str_field(p, "failure_cause"),
        ))),
        "native_validate_checkpoint_frame" => {
            validate_checkpoint_frame(p)?;
            Ok(Value::Bool(true))
        }
        "native_validate_terminal_frame" => {
            validate_terminal_frame(p)?;
            Ok(Value::Bool(true))
        }
        "native_validate_checkpoint_disposition" => {
            validate_checkpoint_disposition(
                bool_field(p, "has_checkpoint", false),
                bool_field(p, "checkpoint_suspended", false),
                p.get("suspended"),
                opt_str_field(p, "status"),
            )?;
            Ok(Value::Bool(true))
        }
        "native_validate_client_init" => {
            validate_client_init(
                str_field(p, "platform"),
                bool_field(p, "binary_is_abs", false),
                p.get("sha256").unwrap_or(&Value::Null),
                p.get("protocol_version").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        }
        "task_runtime_validate_positive_user_id" => Ok(Value::from(validate_positive_user_id(
            p.get("user_id").unwrap_or(&Value::Null),
            str_field(p, "method_name"),
        )?)),

        // ── Native protocol controllers (Group 1) ────────────────────
        "native_approval_step_begin" => native_controllers::approval_step_begin(p),
        "native_approval_step_finish" => native_controllers::approval_step_finish(p),
        "native_approval_consume" => native_controllers::approval_consume(p),
        "native_progress_step_begin" => native_controllers::progress_step_begin(p),
        "native_progress_step_finish" => native_controllers::progress_step_finish(p),
        "native_checkpoint_step_begin" => native_controllers::checkpoint_step_begin(p),
        "native_checkpoint_validate_capture" => native_controllers::checkpoint_validate_capture(p),
        "native_checkpoint_validate_load" => native_controllers::checkpoint_validate_load(p),
        "native_checkpoint_step_finish" => native_controllers::checkpoint_step_finish(p),
        "native_round_step_begin" => native_controllers::round_step_begin(p),
        "native_round_validate_prep" => native_controllers::round_validate_prep(p),
        "native_round_finish_reserve" => native_controllers::round_finish_reserve(p),
        "native_round_settlement_begin" => native_controllers::round_settlement_begin(p),
        "native_round_settlement_finish" => native_controllers::round_settlement_finish(p),
        "native_text_step" => native_controllers::text_step(p),
        "native_terminal_step_begin" => native_controllers::terminal_step_begin(p),
        "native_terminal_step_finish" => native_controllers::terminal_step_finish(p),
        "native_terminal_resolve_reference" => native_controllers::terminal_resolve_reference(p),
        "native_terminal_confirm" => native_controllers::terminal_confirm(p),
        "native_client_classify_frame" => native_controllers::client_classify_frame(p),
        "native_client_validate_terminal_exit" => {
            native_controllers::client_validate_terminal_exit(p)
        }
        "native_client_shutdown_plan" => native_controllers::client_shutdown_plan(p),
        "native_model_step_begin" => native_controllers::model_step_begin(p),
        "native_model_step_finish" => native_controllers::model_step_finish(p),
        "native_model_check_checkpoint_capture" => {
            native_controllers::model_check_checkpoint_capture(
                bool_field(p, "has_pending", false),
                bool_field(p, "has_failure", false),
            )
        }
        "native_model_check_checkpoint_restore" => {
            native_controllers::model_check_checkpoint_restore(
                bool_field(p, "has_pending", false),
                bool_field(p, "has_failure", false),
                u64_field(p, "next_ordinal", 1),
                p.get("state").unwrap_or(&Value::Null),
            )
        }
        "native_tool_prepare_result_frame" => native_controllers::tool_prepare_result_frame(p),

        // ── Stateful BudgetState handle ops (Group 2) ────────────────
        "budget_new" => {
            let b = BudgetState::new(p)?;
            let limits = Value::Object(b.limits.clone());
            let handle = state.alloc_handle();
            state.budgets.insert(handle, b);
            Ok(json!({ "handle": handle, "limits": limits }))
        }
        "budget_drop" => {
            state.budgets.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "budget_inspect_debug" => Ok(get_budget(state, p)?.inspect_debug()),
        "budget_set_debug" => {
            let patch = p.get("patch").and_then(Value::as_object).unwrap_or(p);
            get_budget_mut(state, p)?.set_debug(patch);
            Ok(Value::Bool(true))
        }
        "budget_bind_frontier_observer" => get_budget_mut(state, p)?.bind_frontier_observer(p),
        "budget_begin_publish_frontier" => get_budget_mut(state, p)?.begin_publish_frontier(p),
        "budget_end_publish_frontier" => {
            Ok(get_budget_mut(state, p)?.end_publish_frontier(bool_field(p, "failed", false)))
        }
        "budget_capture_replay_snapshot" => get_budget(state, p)?.capture_replay_snapshot(p),
        "budget_restore_replay_snapshot" => get_budget_mut(state, p)?.restore_replay_snapshot(p),
        "budget_restore_spent_prefix" => get_budget_mut(state, p)?.restore_spent_prefix(p),
        "budget_narrow_limits" => get_budget_mut(state, p)?.narrow_limits(p),
        "budget_bind_attempt_observer" => get_budget_mut(state, p)?.bind_attempt_observer(p),
        "budget_restore_model_account" => get_budget_mut(state, p)?.restore_model_account(p),
        "budget_restore_tool_account" => get_budget_mut(state, p)?.restore_tool_account(p),
        "budget_restore_invoice" => get_budget_mut(state, p)?.restore_invoice(p),
        "budget_restore_shared_account" => get_budget_mut(state, p)?.restore_shared_account(p),
        "budget_capture_shared_account" => get_budget(state, p)?.capture_shared_account(p),
        "budget_capture_actor_account" => get_budget(state, p)?.capture_actor_account(p),
        "budget_validate_pending_tool_checkpoint" => {
            get_budget(state, p)?.validate_pending_tool_checkpoint(p)
        }
        "budget_reconcile_pending_tools" => get_budget_mut(state, p)?.reconcile_pending_tools(p),
        "budget_refuse_pending_tool_recovery" => {
            get_budget_mut(state, p)?.refuse_pending_tool_recovery(p)
        }
        "budget_validate_restored_shared_account" => {
            get_budget(state, p)?.validate_restored_shared_account(p)
        }
        "budget_attach_begin" => get_budget_mut(state, p)?.attach_begin(p),
        "budget_attach_commit" => get_budget_mut(state, p)?.attach_commit(p),
        "budget_attach_void" => Ok(get_budget_mut(state, p)?.attach_void(p)),
        "budget_close_child" => Ok(get_budget_mut(state, p)?.close_child(p)),
        "budget_participant_actuals_complete" => {
            let b = get_budget(state, p)?;
            Ok(Value::Bool(b.participant_actuals_complete(
                str_field(p, "task_id"),
                bool_field(p, "task_is_active_entry", false),
                bool_field(p, "task_actuals_complete", true),
            )))
        }
        "budget_validate_child_invoice_receiver" => {
            get_budget(state, p)?.validate_child_invoice_receiver(p)
        }
        "budget_owned_execution_root" => get_budget(state, p)?.owned_execution_root(p),
        "budget_settled_child_invoice_tokens" => {
            get_budget(state, p)?.settled_child_invoice_tokens(p)
        }
        "budget_validate_child_model_parent" => {
            get_budget(state, p)?.validate_child_model_parent(p)
        }
        "budget_authorizes_model_owner" => {
            let b = get_budget(state, p)?;
            let active_opt = parse_active_tasks(p.get("active_tasks"));
            let active = active_opt.as_ref().unwrap_or(&b.active_cache);
            let task_uid =
                p.get("task_user_id")
                    .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
            let owner = p
                .get("owner")
                .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
            Ok(Value::Bool(b.authorizes_model_owner(
                active,
                str_field(p, "task_id"),
                task_uid,
                owner,
            )))
        }
        "budget_tool_calls_for_control" => {
            let b = get_budget(state, p)?;
            Ok(Value::from(b.tool_calls_for_control(
                str_field(p, "control_id"),
                u64_field(p, "task_tools_admitted", 0),
            )))
        }
        "budget_reserve_tool_begin" => Ok(get_budget_mut(state, p)?.reserve_tool_begin(p)),
        "budget_reserve_tool_commit" => Ok(get_budget_mut(state, p)?.reserve_tool_commit(p)),
        "budget_begin_tool_attempt" => get_budget_mut(state, p)?.begin_tool_attempt(p),
        "budget_commit_tool_attempt" => get_budget_mut(state, p)?.commit_tool_attempt(p),
        "budget_finish_tool_attempt" => Ok(get_budget_mut(state, p)?.finish_tool_attempt(p)),
        "budget_retry_tool_completions" => Ok(get_budget_mut(state, p)?.retry_tool_completions(p)),
        "budget_reserve_model" => get_budget_mut(state, p)?.reserve_model(p),
        "budget_mark_model_dispatched_check" => {
            get_budget(state, p)?.mark_model_dispatched_check(p)
        }
        "budget_mark_model_dispatched_commit" => {
            Ok(get_budget_mut(state, p)?.mark_model_dispatched_commit(u64_field(p, "ordinal", 0)))
        }
        "budget_settle_model" => Ok(get_budget_mut(state, p)?.settle_model(p)),
        "budget_restore_pending_frontier" => get_budget_mut(state, p)?.restore_pending_frontier(p),
        "budget_prepare_actor_prefix" => get_budget(state, p)?.prepare_actor_prefix(p),
        "budget_rebind_actor_prefix" => get_budget_mut(state, p)?.rebind_actor_prefix(p),
        "budget_validate_actor_recipients" => get_budget(state, p)?.validate_actor_recipients(p),
        "budget_rebind_all_begin" => get_budget_mut(state, p)?.rebind_all_begin(p),
        "budget_rebind_all_commit" => {
            Ok(get_budget_mut(state, p)?.rebind_all_commit(bool_field(p, "failed", false)))
        }
        "budget_verify_recovered_actor_account" => {
            get_budget(state, p)?.verify_recovered_actor_account(p)
        }
        "budget_recovered_actor_source" => get_budget(state, p)?.recovered_actor_source(p),
        "budget_recovered_actor_prefix_tokens" => {
            let tok = get_budget(state, p)?.recovered_actor_prefix_tokens(p)?;
            Ok(tok.map(Value::from).unwrap_or(Value::Null))
        }
        "budget_pending_actor_tools" => get_budget(state, p)?.pending_actor_tools(p),
        "budget_reconcile_actor_tools" => get_budget_mut(state, p)?.reconcile_actor_tools(p),
        "budget_refuse_recovered_actor_tools" => {
            get_budget_mut(state, p)?.refuse_recovered_actor_tools(p)
        }

        // ── Stateful TaskRuntimeIndex handle ops (Group 3) ───────────
        "task_runtime_new" => {
            let rt = TaskRuntimeIndex::new(p);
            let mut cfg = rt.config_json();
            let handle = state.alloc_handle();
            state.task_runtimes.insert(handle, rt);
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("handle".into(), Value::from(handle));
            }
            Ok(cfg)
        }
        "task_runtime_drop" => {
            state.task_runtimes.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "task_runtime_prepare_create" => Ok(get_task_runtime_mut(state, p)?.prepare_create(p)),
        "task_runtime_prepare_adopt" => Ok(get_task_runtime_mut(state, p)?.prepare_adopt(p)),
        "task_runtime_plan_append" => get_task_runtime(state, p)?.plan_append(p),
        "task_runtime_classify_before_push_error" => {
            Ok(TaskRuntimeIndex::classify_before_push_error(p))
        }
        "task_runtime_plan_finish_begin" => Ok(get_task_runtime(state, p)?.plan_finish_begin(p)),
        "task_runtime_plan_finish_commit" => get_task_runtime(state, p)?.plan_finish_commit(p),
        "task_runtime_plan_mark_running" => get_task_runtime(state, p)?.plan_mark_running(p),
        "task_runtime_plan_update_fields" => get_task_runtime(state, p)?.plan_update_fields(p),
        "task_runtime_plan_abort_owned" => get_task_runtime(state, p)?.plan_abort_owned(p),
        "task_runtime_plan_remove_owned" => get_task_runtime_mut(state, p)?.plan_remove_owned(p),
        "task_runtime_plan_poll" => Ok(get_task_runtime(state, p)?.plan_poll(p)),
        "task_runtime_cleanup_stale" => Ok(get_task_runtime_mut(state, p)?.cleanup_stale(p)),

        // ── Stateful PushHub, FrontDoor, PushBus ops (Group 4) ───────
        "push_hub_new" => {
            let handle = state.alloc_handle();
            state.push_hubs.insert(handle, PushHubState::new());
            Ok(json!({ "handle": handle }))
        }
        "push_hub_drop" => {
            state.push_hubs.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "push_hub_set_draining" => {
            Ok(get_push_hub_mut(state, p)?.set_draining(bool_field(p, "draining", false)))
        }
        "push_hub_register" => get_push_hub_mut(state, p)?.register(
            u64_field(p, "client_id", 0),
            p.get("user_id").unwrap_or(&Value::Null),
        ),
        "push_hub_unregister" => {
            Ok(get_push_hub_mut(state, p)?.unregister(u64_field(p, "client_id", 0)))
        }
        "push_hub_subscribe" => get_push_hub_mut(state, p)?.subscribe(
            u64_field(p, "client_id", 0),
            p.get("user_id").unwrap_or(&Value::Null),
            str_field(p, "channel"),
            opt_str_field(p, "task_id").unwrap_or("*"),
        ),
        "push_hub_unsubscribe" => Ok(get_push_hub_mut(state, p)?.unsubscribe(
            u64_field(p, "client_id", 0),
            str_field(p, "channel"),
            opt_str_field(p, "task_id").unwrap_or("*"),
        )),
        "push_hub_has_subscriber" => Ok(Value::Bool(get_push_hub(state, p)?.has_subscriber(
            str_field(p, "channel"),
            p.get("user_id").unwrap_or(&Value::Null),
        )?)),
        "push_hub_live_subscriptions" => Ok(get_push_hub(state, p)?.live_subscriptions()),
        "push_hub_plan_delivery" => {
            Ok(get_push_hub(state, p)?.plan_delivery(p.get("frame").unwrap_or(&Value::Null)))
        }
        "push_hub_build_health" => Ok(get_push_hub(state, p)?.build_health(p)),
        "push_hub_subscriptions_snapshot" => Ok(get_push_hub(state, p)?.subscriptions_snapshot()),

        "front_door_new" => {
            let cap = u64_field(p, "capacity", 16384) as usize;
            let handle = state.alloc_handle();
            state.front_doors.insert(handle, FrontDoorState::new(cap));
            Ok(json!({ "handle": handle }))
        }
        "front_door_drop" => {
            state.front_doors.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "front_door_handle_op" => {
            let op_map = p
                .get("op")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let outbox_len = u64_field(p, "outbox_len", 0) as usize;
            Ok(get_front_door_mut(state, p)?.handle_op(&op_map, outbox_len))
        }
        "front_door_forward_frame" => Ok(get_front_door_mut(state, p)?.forward_frame(
            str_field(p, "channel"),
            str_field(p, "task_id"),
            str_field(p, "user_id"),
            opt_str_field(p, "latest_key"),
            u64_field(p, "outbox_len", 0) as usize,
        )),
        "front_door_forward_rpc" => Ok(get_front_door_mut(state, p)?.forward_rpc(
            i64_field(p, "socket_id", 0),
            str_field(p, "encoded_text"),
            u64_field(p, "outbox_len", 0) as usize,
        )),
        "front_door_update_build_id" => Ok(get_front_door_mut(state, p)?.update_build_id(
            str_field(p, "build_id"),
            u64_field(p, "outbox_len", 0) as usize,
        )),
        "front_door_disconnect" => {
            Ok(get_front_door_mut(state, p)?.disconnect(bool_field(p, "clear", false)))
        }

        "push_bus_new" => {
            let bus = PushBusState::new(
                bool_field(p, "available", false),
                f64_field(p, "retry_min", 0.5),
                f64_field(p, "retry_max", 30.0),
            );
            let handle = state.alloc_handle();
            state.push_buses.insert(handle, bus);
            Ok(json!({ "handle": handle }))
        }
        "push_bus_drop" => {
            state.push_buses.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "push_bus_mark_failed" => Ok(get_push_bus_mut(state, p)?.mark_failed(
            str_field(p, "operation"),
            str_field(p, "error_str"),
            f64_field(p, "now", 0.0),
            f64_field(p, "jitter_factor", 1.0),
        )),
        "push_bus_can_dial" => Ok(Value::Bool(
            get_push_bus(state, p)?
                .can_dial(bool_field(p, "stopped", false), f64_field(p, "now", 0.0)),
        )),
        "push_bus_mark_connected" => Ok(get_push_bus_mut(state, p)?.mark_connected()),
        "push_bus_mark_subscribed" => {
            Ok(Value::Bool(get_push_bus_mut(state, p)?.mark_subscribed()))
        }
        "push_bus_mark_unsubscribed" => Ok(Value::Bool(
            get_push_bus_mut(state, p)?.mark_unsubscribed(bool_field(p, "clear_available", false)),
        )),
        "push_bus_health" => Ok(get_push_bus(state, p)?
            .health(bool_field(p, "has_client", false), f64_field(p, "now", 0.0))),
        "push_bus_wait_seconds" => Ok(json!(
            get_push_bus(state, p)?.wait_seconds(f64_field(p, "now", 0.0))
        )),
        "push_bus_get_retry_delay" => Ok(json!(get_push_bus(state, p)?.get_retry_delay())),
        "push_bus_set_retry_delay" => {
            get_push_bus_mut(state, p)?.set_retry_delay(
                f64_field(p, "delay", 0.5),
                p.get("next_retry_at").and_then(Value::as_f64),
            );
            Ok(Value::Bool(true))
        }
        "push_bus_select_backend" => Ok(Value::String(
            select_push_bus_backend(opt_str_field(p, "raw_env")).to_owned(),
        )),

        // ── Direct stream ops (Group 5) ──────────────────────────────
        "direct_stream_prepare_config" => direct_stream::prepare_config(p),
        "direct_stream_format_chunk" => Ok(Value::String(direct_stream::format_chunk(p))),
        "direct_stream_format_final" => direct_stream::format_final(p),
        "direct_stream_classify_error" => Ok(direct_stream::classify_error(p)),
        "direct_stream_on_restart" => Ok(direct_stream::on_restart(
            bool_field(p, "consumer_attached", true),
            bool_field(p, "emitted_delta", false),
            str_field(p, "reason"),
        )),

        // ── Worker pool & Group 6 extensions ─────────────────────────
        "worker_input_plan_write" => worker_input_plan_write(p),
        "worker_pump_classify_frame" => worker_pump_classify_frame(p),
        "worker_pool_new" => {
            let pool = WorkerPoolState::new(p.get("idle_workers").unwrap_or(&Value::Null))?;
            let handle = state.alloc_handle();
            state.worker_pools.insert(handle, pool);
            Ok(json!({ "handle": handle }))
        }
        "worker_pool_drop" => {
            state.worker_pools.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "worker_pool_acquire_plan" => get_worker_pool_mut(state, p)?.acquire_plan(p),
        "worker_pool_release_plan" => get_worker_pool_mut(state, p)?.release_plan(p),

        "events_evaluate_violation" => evaluate_violation(
            str_field(p, "event_type_repr"),
            &parse_string_vec(p.get("violations")),
            opt_str_field(p, "env_mode"),
            bool_field(p, "is_pytest", false),
            bool_field(p, "already_warned", false),
        ),
        "events_extract_types_and_assert" => {
            extract_types_and_assert(
                p.get("events").unwrap_or(&Value::Null),
                str_field(p, "consumer"),
            )?;
            Ok(Value::Bool(true))
        }
        "events_bootstrap_sets" => Ok(bootstrap_sets()),

        "session_reconcile_overdue" => {
            let handles = parse_u64_vec(p.get("handles"));
            Ok(reconcile_overdue_sessions(
                &mut state.sessions,
                &handles,
                f64_field(p, "now_monotonic", 0.0),
            ))
        }
        "session_active_snapshots" => {
            let handles = parse_u64_vec(p.get("handles"));
            Ok(active_session_snapshots(
                &state.sessions,
                &handles,
                i64_field(p, "limit", 256),
                f64_field(p, "now_monotonic", 0.0),
            ))
        }

        "archive_compute_gzip_limit" => Ok(Value::from(compute_gzip_limit(
            u64_field(p, "max_unpacked", 0),
            u64_field(p, "max_metadata", 0),
            u64_field(p, "max_members", 0),
            u64_field(p, "blocksize", 512),
            u64_field(p, "recordsize", 10240),
        ))),
        "archive_validate_member_entry" => {
            let total_after = validate_archive_member_entry(
                str_field(p, "name"),
                bool_field(p, "is_file", false),
                bool_field(p, "is_sparse", false),
                bool_field(p, "already_seen", false),
                i64_field(p, "size", -1),
                u64_field(p, "records_count", 0) as usize,
                u64_field(p, "max_members", 0) as usize,
                u64_field(p, "total_before", 0),
                u64_field(p, "max_unpacked", 0),
                bool_field(p, "is_image_member", false),
                u64_field(p, "binary_bytes", 0),
                bool_field(p, "retain", false),
                u64_field(p, "max_metadata", 0),
            )?;
            Ok(json!({ "total_after": total_after }))
        }
        "archive_validate_library_params" => {
            validate_library_params(
                p.get("archive_sha256"),
                p.get("application_version").unwrap_or(&Value::Null),
                p.get("binary_bytes").unwrap_or(&Value::Null),
                u64_field(p, "max_unpacked", 0),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_validate_library_manifest" => {
            validate_library_manifest(
                &parse_string_vec(p.get("manifest_files")),
                str_field(p, "contract_member"),
                opt_str_field(p, "target_arch"),
                str_field(p, "host_os"),
                str_field(p, "host_machine"),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_validate_host_target" => {
            validate_host_target(
                opt_str_field(p, "target_arch"),
                str_field(p, "host_os"),
                str_field(p, "host_machine"),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_validate_duplicate_request" => {
            validate_duplicate_request(
                str_field(p, "stage"),
                bool_field(p, "closed", false),
                p.get("binary_bytes").unwrap_or(&Value::Null),
                p.get("image_size").and_then(Value::as_u64),
            )?;
            Ok(Value::Bool(true))
        }
        "archive_resolve_library_extension" => {
            let declared = p
                .get("declared_contracts")
                .map(|v| parse_string_vec(Some(v)));
            resolve_library_extension(
                str_field(p, "extension_name"),
                bool_field(p, "closed", false),
                declared.as_deref(),
                opt_str_field(p, "contract_member"),
            )?;
            Ok(Value::Bool(true))
        }
        "token_count_resolve_encoding" => {
            let spec = p
                .get("encodings_spec")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            token_count_resolve_encoding(p.get("encoding").unwrap_or(&Value::Null), &spec)
        }
        "token_count_check_status" => {
            let spec = p
                .get("status_spec")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(token_count_check_status(u64_field(p, "status", 0), &spec))
        }

        "run_contract_constants" => Ok(run_contract_constants()),

        "abort_signal_plan_plant" => Ok(abort_signal_plan_plant(
            str_field(p, "kind"),
            str_field(p, "task_id"),
            i64_field(p, "user_id", 0),
            bool_field(p, "distributed", false),
        )),
        "abort_signal_evaluate_sweep" => {
            let entries = p
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(abort_signal_evaluate_sweep(
                str_field(p, "kind"),
                &entries,
                f64_field(p, "now", 0.0),
            ))
        }

        "terminal_delivery_new" => {
            let td = TerminalDeliveryState::new(
                str_field(p, "task_id"),
                p.get("owner_user_id").unwrap_or(&Value::Null),
                bool_field(p, "validate_bind", false),
                bool_field(p, "receiver_callable", true),
                bool_field(p, "already_bound", false),
                bool_field(p, "has_preparer", false),
                bool_field(p, "preparer_callable", true),
            )?;
            let handle = state.alloc_handle();
            state.terminal_deliveries.insert(handle, td);
            Ok(json!({ "handle": handle }))
        }
        "terminal_delivery_drop" => {
            state.terminal_deliveries.remove(&u64_field(p, "handle", 0));
            Ok(Value::Bool(true))
        }
        "terminal_delivery_begin_prepare" => {
            let actual_uid = p
                .get("actual_owner_user_id")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64);
            get_terminal_delivery_mut(state, p)?.begin_prepare(
                opt_str_field(p, "actual_task_id"),
                actual_uid,
                str_field(p, "status"),
                str_field(p, "content"),
                i64_field(p, "content_epoch", 0),
                bool_field(p, "has_preparer", false),
            )
        }
        "terminal_delivery_finish_prepare" => get_terminal_delivery_mut(state, p)?.finish_prepare(
            bool_field(p, "succeeded", false),
            p.get("value"),
            p.get("identity"),
        ),
        "terminal_delivery_begin_deliver" => {
            let actual_uid = p
                .get("actual_owner_user_id")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64);
            get_terminal_delivery_mut(state, p)?.begin_deliver(
                opt_str_field(p, "actual_task_id"),
                actual_uid,
                str_field(p, "status"),
            )
        }
        "terminal_delivery_finish_deliver" => get_terminal_delivery_mut(state, p)?.finish_deliver(
            bool_field(p, "acknowledged", false),
            bool_field(p, "failed", false),
        ),

        "limits_evaluate_admit_tool" => Ok(evaluate_admit_tool(
            p.get("limits").unwrap_or(&Value::Null),
            opt_str_field(p, "budget_reason"),
            u64_field(p, "usage_total_tokens", 0),
            u64_field(p, "control_tool_calls", 0),
            u64_field(p, "admitted", 0),
            f64_field(p, "now_s", 0.0),
        )),

        "profiles_load_from_dir" => Ok(profiles_load_from_dir(
            str_field(p, "profiles_dir"),
            opt_str_field(p, "mode").unwrap_or("list"),
            opt_str_field(p, "name"),
            p.get("cfg").and_then(Value::as_object),
        )),

        other => Err(CoreError::value(format!(
            "unknown tofu-agent-core op: {other}"
        ))),
    }
}

fn get_session<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a SessionState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .sessions
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown ExecutionSession handle: {handle}")))
}

fn get_session_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut SessionState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .sessions
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown ExecutionSession handle: {handle}")))
}

fn get_fair_lane<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a FairLaneState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .fair_lanes
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown FairLane handle: {handle}")))
}

fn get_fair_lane_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut FairLaneState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .fair_lanes
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown FairLane handle: {handle}")))
}

fn get_admission<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a AdmissionLedger, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .admissions
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown Admission handle: {handle}")))
}

fn get_admission_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut AdmissionLedger, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .admissions
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown Admission handle: {handle}")))
}

fn get_budget<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a BudgetState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .budgets
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown BudgetState handle: {handle}")))
}

fn get_budget_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut BudgetState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .budgets
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown BudgetState handle: {handle}")))
}

fn resolve_budget_snapshot(
    state: &RpcState,
    p: &Map<String, Value>,
) -> Result<BudgetSnapshotInput, CoreError> {
    if p.contains_key("handle") {
        let bs = get_budget(state, p)?;
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        Ok(bs.to_snapshot_input(active_opt.as_ref()))
    } else {
        BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))
    }
}

fn get_task_runtime<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a TaskRuntimeIndex, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .task_runtimes
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown TaskRuntime handle: {handle}")))
}

fn get_task_runtime_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut TaskRuntimeIndex, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .task_runtimes
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown TaskRuntime handle: {handle}")))
}

fn get_push_hub<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a PushHubState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .push_hubs
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown PushHub handle: {handle}")))
}

fn get_push_hub_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut PushHubState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .push_hubs
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown PushHub handle: {handle}")))
}

fn get_front_door_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut FrontDoorState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .front_doors
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown FrontDoor handle: {handle}")))
}

fn get_push_bus<'a>(
    state: &'a RpcState,
    p: &Map<String, Value>,
) -> Result<&'a PushBusState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .push_buses
        .get(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown PushBus handle: {handle}")))
}

fn get_push_bus_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut PushBusState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .push_buses
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown PushBus handle: {handle}")))
}

fn get_worker_pool_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut WorkerPoolState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .worker_pools
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown WorkerPool handle: {handle}")))
}

fn get_terminal_delivery_mut<'a>(
    state: &'a mut RpcState,
    p: &Map<String, Value>,
) -> Result<&'a mut TerminalDeliveryState, CoreError> {
    let handle = u64_field(p, "handle", 0);
    state
        .terminal_deliveries
        .get_mut(&handle)
        .ok_or_else(|| CoreError::runtime(format!("unknown TerminalDelivery handle: {handle}")))
}

fn parse_u64_vec(val: Option<&Value>) -> Vec<u64> {
    val.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn parse_eviction_candidates(val: Option<&Value>) -> Vec<(String, bool, f64)> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|row| {
                    let arr = row.as_array()?;
                    if arr.len() >= 3 {
                        Some((
                            arr[0].as_str()?.to_owned(),
                            arr[1].as_bool()?,
                            arr[2].as_f64()?,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_version_and_session_lifecycle() {
        let mut st = RpcState::new();
        let ver = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-agent-core");

        let created = dispatch_op(
            &mut st,
            "session_new",
            &json!({
                "execution_id": "ex-rpc-1",
                "kind": "chat",
                "owner_user_id": 1,
                "request_id": "r-1",
                "now_monotonic": 10.0,
            }),
        )
        .unwrap();
        let handle = created["handle"].as_u64().unwrap();
        let adv = dispatch_op(
            &mut st,
            "session_advance",
            &json!({ "handle": handle, "target": "routed", "now_monotonic": 11.0 }),
        )
        .unwrap();
        assert_eq!(adv["changed"], json!(true));
        dispatch_op(&mut st, "session_drop", &json!({ "handle": handle })).unwrap();
        assert!(dispatch_op(&mut st, "session_state", &json!({ "handle": handle })).is_err());
    }

    #[test]
    fn rpc_stateful_budget_task_runtime_push_worker_and_terminal_delivery() {
        let mut st = RpcState::new();

        // BudgetState lifecycle
        let b = dispatch_op(
            &mut st,
            "budget_new",
            &json!({
                "root_id": "root-rpc",
                "limits": {"max_tokens": 500, "max_tool_calls": 3, "deadline": null},
                "root_user_id": 42,
                "root_status": "running",
            }),
        )
        .unwrap();
        let bh = b["handle"].as_u64().unwrap();
        let cons = dispatch_op(&mut st, "budget_consumption", &json!({ "handle": bh })).unwrap();
        assert_eq!(cons["tokens"], json!(0));
        let res = dispatch_op(
            &mut st,
            "budget_reserve_model",
            &json!({
                "handle": bh,
                "task_id": "root-rpc",
                "task_status": "running",
                "input_tokens": 20,
                "max_output_tokens": 50,
                "minimum_output_tokens": 1,
                "now_s": 1.0,
            }),
        )
        .unwrap();
        assert_eq!(res["action"], json!("admit"));
        let settled = dispatch_op(
            &mut st,
            "budget_settle_model",
            &json!({
                "handle": bh,
                "ordinal": res["ordinal"],
                "observed_tokens": 35,
                "usage_complete": true,
                "usage_is_none": false,
            }),
        )
        .unwrap();
        assert_eq!(settled["new_task_actual"], json!(35));
        dispatch_op(&mut st, "budget_drop", &json!({ "handle": bh })).unwrap();

        // TaskRuntimeIndex lifecycle
        let rt = dispatch_op(
            &mut st,
            "task_runtime_new",
            &json!({
                "kind": "chat",
                "ttl": 60.0,
                "max_tasks": 10,
                "policy_task_capacity": 64,
                "policy_event_capacity": 512,
                "policy_replay_byte_capacity": 1048576,
                "policy_event_max_bytes": 1048576,
            }),
        )
        .unwrap();
        let rth = rt["handle"].as_u64().unwrap();
        let created = dispatch_op(
            &mut st,
            "task_runtime_prepare_create",
            &json!({
                "handle": rth,
                "task_id": "t-1",
                "owner_user_id": 7,
                "request_id": "req-1",
                "now": 100.0,
            }),
        )
        .unwrap();
        assert_eq!(created["task_fields"]["status"], json!("pending"));
        let fin = dispatch_op(
            &mut st,
            "task_runtime_plan_finish_begin",
            &json!({
                "handle": rth,
                "task_exists": true,
                "status": "running",
                "abort_requested": false,
                "has_envelope": false,
            }),
        )
        .unwrap();
        assert_eq!(fin["claim"], json!(true));
        assert_eq!(fin["requested_outcome"], json!("completed"));
        dispatch_op(&mut st, "task_runtime_drop", &json!({ "handle": rth })).unwrap();

        // PushHub + FrontDoor + PushBus
        let ph = dispatch_op(&mut st, "push_hub_new", &json!({})).unwrap()["handle"]
            .as_u64()
            .unwrap();
        dispatch_op(
            &mut st,
            "push_hub_register",
            &json!({ "handle": ph, "client_id": 1, "user_id": 9 }),
        )
        .unwrap();
        dispatch_op(
            &mut st,
            "push_hub_subscribe",
            &json!({ "handle": ph, "client_id": 1, "user_id": 9, "channel": "chat", "task_id": "t1" }),
        )
        .unwrap();
        let deliv = dispatch_op(
            &mut st,
            "push_hub_plan_delivery",
            &json!({ "handle": ph, "frame": { "channel": "chat", "taskId": "t1", "_ownerUserId": "9" } }),
        )
        .unwrap();
        assert_eq!(deliv["target_client_ids"], json!([1]));
        dispatch_op(&mut st, "push_hub_drop", &json!({ "handle": ph })).unwrap();

        let fdh = dispatch_op(&mut st, "front_door_new", &json!({ "capacity": 8 })).unwrap()
            ["handle"]
            .as_u64()
            .unwrap();
        let fd_op = dispatch_op(
            &mut st,
            "front_door_handle_op",
            &json!({ "handle": fdh, "op": { "op": "heartbeat" }, "outbox_len": 0 }),
        )
        .unwrap();
        assert_eq!(fd_op["action"], json!("heartbeat"));
        dispatch_op(&mut st, "front_door_drop", &json!({ "handle": fdh })).unwrap();

        let pbh = dispatch_op(&mut st, "push_bus_new", &json!({ "available": false })).unwrap()
            ["handle"]
            .as_u64()
            .unwrap();
        let pb_fail = dispatch_op(
            &mut st,
            "push_bus_mark_failed",
            &json!({ "handle": pbh, "operation": "publish", "error_str": "down", "now": 50.0 }),
        )
        .unwrap();
        assert_eq!(pb_fail["should_warn"], json!(true));
        dispatch_op(&mut st, "push_bus_drop", &json!({ "handle": pbh })).unwrap();

        // WorkerPool + TerminalDelivery + Group 6 stateless helpers
        let wph = dispatch_op(&mut st, "worker_pool_new", &json!({ "idle_workers": 2 })).unwrap()
            ["handle"]
            .as_u64()
            .unwrap();
        dispatch_op(&mut st, "worker_pool_drop", &json!({ "handle": wph })).unwrap();

        let tdh = dispatch_op(
            &mut st,
            "terminal_delivery_new",
            &json!({
                "task_id": "t-td",
                "owner_user_id": 3,
                "validate_bind": true,
                "receiver_callable": true,
                "already_bound": false,
                "has_preparer": true,
                "preparer_callable": true,
            }),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let prep = dispatch_op(
            &mut st,
            "terminal_delivery_begin_prepare",
            &json!({
                "handle": tdh,
                "actual_task_id": "t-td",
                "actual_owner_user_id": 3,
                "status": "done",
                "content": "hello",
                "content_epoch": 1,
                "has_preparer": true,
            }),
        )
        .unwrap();
        assert_eq!(prep["action"], json!("prepare"));
        let fin_p = dispatch_op(
            &mut st,
            "terminal_delivery_finish_prepare",
            &json!({
                "handle": tdh,
                "succeeded": true,
                "value": {"saved": true},
                "identity": prep["identity"],
            }),
        )
        .unwrap();
        assert_eq!(fin_p["prepared"]["saved"], json!(true));
        dispatch_op(&mut st, "terminal_delivery_drop", &json!({ "handle": tdh })).unwrap();

        // Events / RunContract / Limits / DirectStream / FairLane poll / Profiles
        let ev_sets = dispatch_op(&mut st, "events_bootstrap_sets", &json!({})).unwrap();
        assert!(ev_sets["event_types"].as_array().unwrap().len() > 5);
        let rc = dispatch_op(&mut st, "run_contract_constants", &json!({})).unwrap();
        assert_eq!(
            rc["AGENT_EVIDENCE_VERSION"],
            json!("tofu.agent-runtime-evidence/v1")
        );
        let lim = dispatch_op(
            &mut st,
            "limits_evaluate_admit_tool",
            &json!({
                "limits": {"max_tokens": null, "max_tool_calls": 1, "deadline": null},
                "admitted": 1,
                "now_s": 1.0,
            }),
        )
        .unwrap();
        assert_eq!(lim["admitted"], json!(false));
        let ds = dispatch_op(
            &mut st,
            "direct_stream_format_chunk",
            &json!({"completion_id": "c1", "model": "m1", "created": 10, "role": true}),
        )
        .unwrap();
        assert!(ds.as_str().unwrap().starts_with("data: "));
        let prof = dispatch_op(
            &mut st,
            "profiles_load_from_dir",
            &json!({"profiles_dir": "/nonexistent-tofu-dir-test", "mode": "list"}),
        )
        .unwrap();
        assert!(prof["profiles"]
            .as_object()
            .unwrap()
            .contains_key("minimal"));
    }

    #[test]
    fn rpc_group6_extensions_and_session_reconcile() {
        let mut st = RpcState::new();

        // Session batch reconcile & snapshots
        let s1 = dispatch_op(
            &mut st,
            "session_new",
            &json!({
                "execution_id": "ex-over-1",
                "kind": "chat",
                "owner_user_id": 1,
                "deadline_seconds": 5.0,
                "now_monotonic": 10.0,
            }),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let rec = dispatch_op(
            &mut st,
            "session_reconcile_overdue",
            &json!({"handles": [s1], "now_monotonic": 20.0}),
        )
        .unwrap();
        assert_eq!(rec["overdue"], json!(1));
        assert_eq!(rec["cancelled_kinds"], json!(["chat"]));
        let snaps = dispatch_op(
            &mut st,
            "session_active_snapshots",
            &json!({"handles": [s1], "limit": 10, "now_monotonic": 20.0}),
        )
        .unwrap();
        assert_eq!(snaps.as_array().unwrap().len(), 1);
        dispatch_op(&mut st, "session_drop", &json!({"handle": s1})).unwrap();

        // Archive / token count helpers
        let gz = dispatch_op(
            &mut st,
            "archive_compute_gzip_limit",
            &json!({"max_unpacked": 1000, "max_metadata": 200, "max_members": 4}),
        )
        .unwrap();
        assert_eq!(gz, json!(1000 + 200 + (3 * 4 + 2) * 512 + 10240));
        let enc = dispatch_op(
            &mut st,
            "token_count_resolve_encoding",
            &json!({"encoding": "o200k_base", "encodings_spec": {"CL100K": 1, "O200K": 2}}),
        )
        .unwrap();
        assert_eq!(enc, json!(2));
        let chk = dispatch_op(
            &mut st,
            "token_count_check_status",
            &json!({"status": 3, "status_spec": {"OK": 0, "INVALID": 3}}),
        )
        .unwrap();
        assert_eq!(chk["ok"], json!(false));
        assert_eq!(chk["error"], json!("native token count failed: INVALID"));

        // Abort signal planning & sweep
        let plan = dispatch_op(
            &mut st,
            "abort_signal_plan_plant",
            &json!({"kind": "interrupt", "task_id": "t1", "user_id": 5, "distributed": true}),
        )
        .unwrap();
        assert_eq!(plan["flag_kind"], json!("cmd-interrupt"));
        let sweep = dispatch_op(
            &mut st,
            "abort_signal_evaluate_sweep",
            &json!({
                "kind": "interrupt",
                "now": 100.0,
                "entries": [
                    {"task_id": "t1", "owner": 5, "flag_value": "5", "subprocess_pid": 999},
                    {"task_id": "t2", "owner": 5, "flag_value": "99", "subprocess_pid": 888},
                ]
            }),
        )
        .unwrap();
        assert_eq!(sweep["delete_keys"], json!(["t1"]));
        assert_eq!(sweep["actions"].as_array().unwrap().len(), 1);

        // FairLane compound worker_poll
        let fl = dispatch_op(
            &mut st,
            "fair_lane_new",
            &json!({"max_workers": 2, "queue_capacity": 0, "idle_seconds": 5.0}),
        )
        .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let sub = dispatch_op(
            &mut st,
            "fair_lane_submit",
            &json!({"handle": fl, "job_id": "j1", "owner_key": "u1", "queued_at": 1.0, "resident_threads": 1}),
        )
        .unwrap();
        assert_eq!(sub["publish"]["resident_threads"], json!(1));
        let poll = dispatch_op(
            &mut st,
            "fair_lane_worker_poll",
            &json!({"handle": fl, "resident_threads": 1, "after_timeout": false}),
        )
        .unwrap();
        assert_eq!(poll["action"], json!("pop"));
        assert_eq!(poll["job_id"], json!("j1"));
        let wait_poll = dispatch_op(
            &mut st,
            "fair_lane_worker_poll",
            &json!({"handle": fl, "resident_threads": 1, "after_timeout": false}),
        )
        .unwrap();
        assert_eq!(wait_poll["action"], json!("wait"));
        dispatch_op(&mut st, "fair_lane_drop", &json!({"handle": fl})).unwrap();

        // Events evaluate violation & extract_types_and_assert
        let warn = dispatch_op(
            &mut st,
            "events_evaluate_violation",
            &json!({"event_type_repr": "'x'", "violations": ["bad"], "env_mode": "warn", "already_warned": false}),
        )
        .unwrap();
        assert_eq!(warn["action"], json!("warn"));
        let strict_err = dispatch_op(
            &mut st,
            "events_evaluate_violation",
            &json!({"event_type_repr": "'x'", "violations": ["bad"], "env_mode": "strict"}),
        )
        .unwrap_err();
        assert_eq!(strict_err.error_type, "EventContractError");
        assert!(dispatch_op(
            &mut st,
            "events_extract_types_and_assert",
            &json!({"events": [{"payload": {"type": "done"}}], "consumer": "test"}),
        )
        .is_ok());
    }
}

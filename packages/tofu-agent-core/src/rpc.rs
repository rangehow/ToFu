//! Unified JSON-lines RPC dispatcher and stateful handle store for `tofu-agent-core`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::archive_policy::{
    build_worker_wire_frame, encode_bounded_frame, validate_archive_inspect_params,
    validate_archive_manifest_and_inventory, validate_archive_self_check,
    validate_executable_self_check, validate_pin_identity, validate_worker_envelope,
};
use crate::budget::{charge_cuts_bytes, validate_pending_actor_tools, BudgetSnapshotInput};
use crate::budget_ops::{
    validate_actor_batch_set, validate_bind_attempt_observer, validate_bind_frontier_observer,
    validate_narrow_limits_pristine, validate_prepare_actor_prefix, validate_restore_invoice,
    validate_restore_model_account, validate_restore_pending_frontier,
    validate_restore_replay_snapshot, validate_restore_shared_account,
    validate_restore_spent_prefix, validate_restore_tool_account,
};
use crate::clock_delivery::{
    canonicalize_terminal_payload, clock_at_monotonic_ms, clock_now_ms, compute_clock_stamps,
    resolve_principal_key, terminal_persistence_identity, validate_terminal_identity,
};
use crate::events::{
    assert_registered_event_types, check_build_event, check_build_push_frame, is_registered,
    is_registered_phase, registry, require_registered_event, validate_custom_schema_tags,
    validate_event_tags, validate_event_value, validate_push_frame_tags, validate_push_frame_value,
};
use crate::fair_lane::FairLaneState;
use crate::frontier::{
    charge_cut_bytes, validate_frontier, validate_frontier_relationships,
    validate_recovery_transition, validate_shared_account, validate_snapshot,
};
use crate::limits::{
    count_tool_calls, evaluate_local_limit_reason, execution_deadline_unix_ms, narrow_limits_maps,
    validate_execution_limits, with_run_deadline,
};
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
    personal_capabilities_json, resolve_personal_flag, resolve_profile_name,
};
use crate::progress::{
    compute_nonretryable_failure_signature, counted_result_evidence, tool_calls_signature,
    tool_result_evidence, visible_result_evidence, ProgressLedgerState,
};
use crate::push::{
    bridge_request_authorized, bridge_token, is_loopback_peer, prepare_push_publication,
    require_owner_user_id, resolve_push_budget, resolve_push_event_queue_capacity,
    strip_internal_frame_keys,
};
use crate::run_contract::{
    apply_storage_free_runtime_policy, build_agent_config, project_agent_event_evidence,
    project_agent_evidence, project_agent_result, resolve_tool_selection,
};
use crate::runtime_helpers::{
    build_direct_stream_error_sse, build_poll_extras, build_retention_stats, evaluate_stall_reap,
    validate_checkpoint_disposition, validate_checkpoint_frame, validate_client_init,
    validate_positive_user_id, validate_progress_observation, validate_progress_request_frame,
    validate_round_request_frame, validate_round_settlement_frame, validate_terminal_frame,
    AdmissionLedger, AdmissionLedgerMap,
};
use crate::session::{execution_outcome_for_task, ExecutionPhase, SessionState};
use crate::task_runtime::{
    aggregate_runtime_stats, bounded_runtime_limit, build_terminal_event,
    compute_event_window_update, epoch_ms, is_terminal_reclaimable, persistence_failure_detail,
    resolve_retention_budget, resolve_terminal_status, retained_since, select_capacity_victims,
    select_ttl_expired, validate_custom_fields,
};
use crate::{CoreError, VERSION};

/// Stateful per-daemon session/lane/admission store (handles dropped via `*_drop`).
#[derive(Debug, Default)]
pub struct RpcState {
    next_handle: u64,
    sessions: HashMap<u64, SessionState>,
    fair_lanes: HashMap<u64, FairLaneState>,
    admissions: AdmissionLedgerMap,
}

impl RpcState {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            sessions: HashMap::new(),
            fair_lanes: HashMap::new(),
            admissions: HashMap::new(),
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
            let sig = compute_nonretryable_failure_signature(
                str_field(p, "code"),
                p.get("fn_name"),
                p.get("arguments").unwrap_or(&Value::Null),
                opt_str_field(p, "batch_field"),
                p.get("payload"),
            );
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
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            let (t, c) = b.consumption();
            Ok(json!({ "tokens": t, "tool_calls": c, "complete": b.actuals_complete() }))
        }
        "budget_is_live_descendant" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(b.is_live_descendant(str_field(p, "child_id"))))
        }
        "budget_reason" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            let r = b.reason(u64_field(p, "pending_tools", 0), f64_field(p, "now_s", 0.0));
            Ok(r.map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        }
        "budget_validate_child_parent" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            b.validate_child_parent(str_field(p, "parent_id"), f64_field(p, "now_s", 0.0))?;
            Ok(Value::Bool(true))
        }
        "budget_allowance_snapshot" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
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
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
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
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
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
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            let r =
                b.evaluate_reserve_tool(opt_str_field(p, "control_id"), f64_field(p, "now_s", 0.0));
            Ok(r.map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        }
        "budget_continuity_snapshot" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            Ok(b.continuity_snapshot())
        }
        "budget_build_replay_snapshot" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            b.build_replay_snapshot(
                i64_field(p, "owner", 0),
                bool_field(p, "participant_known", true),
            )
        }
        "budget_build_shared_account" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            b.build_shared_account(
                i64_field(p, "owner", 0),
                u64_field(p, "task_usage_tokens", 0),
                p.get("counter_policy").unwrap_or(&Value::Null),
            )
        }
        "budget_build_actor_account" => {
            let b = BudgetSnapshotInput::from_json(p.get("budget").unwrap_or(&Value::Null))?;
            b.build_actor_account(
                i64_field(p, "owner", 0),
                str_field(p, "actor_task_id"),
                u64_field(p, "caller_usage_tokens", 0),
                p.get("counter_policy").unwrap_or(&Value::Null),
            )
        }
        "budget_build_frontier" => {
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
            let lane = get_fair_lane_mut(state, p)?;
            lane.submit(
                str_field(p, "job_id"),
                str_field(p, "owner_key"),
                bool_field(p, "front_of_owner_queue", false),
                f64_field(p, "queued_at", 0.0),
            )
        }
        "fair_lane_rollback" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.rollback_submit(str_field(p, "job_id")))
        }
        "fair_lane_cancel" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.cancel_task(str_field(p, "job_id")))
        }
        "fair_lane_forget_cancelled" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.forget_cancelled(str_field(p, "job_id")))
        }
        "fair_lane_pop_next" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.pop_next())
        }
        "fair_lane_mark_started" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.mark_started(str_field(p, "job_id"), bool_field(p, "accepted", false)))
        }
        "fair_lane_mark_finished" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.mark_finished(str_field(p, "job_id")))
        }
        "fair_lane_record_retirement" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.record_retirement())
        }
        "fair_lane_shutdown" => {
            let lane = get_fair_lane_mut(state, p)?;
            Ok(lane.shutdown(bool_field(p, "cancel_pending", false)))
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
}

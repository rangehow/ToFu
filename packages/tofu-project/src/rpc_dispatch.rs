//! `lib/project_dispatch/` RPC operation router.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use crate::dispatch_changes_budget as dcb;
use crate::dispatch_continuation_delegation as dcd;
use crate::dispatch_core as dc;
use crate::error::{ProjectError, ProjectResult};
use crate::rpc::RpcState;

fn req_str<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field {key}")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn vec_values(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn vec_strings(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn map_strings(payload: &Value, key: &str) -> HashMap<String, String> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn map_values(payload: &Value, key: &str) -> HashMap<String, Value> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_op_dispatch(
    _state: &mut RpcState,
    op: &str,
    payload: &Value,
) -> Option<ProjectResult<Value>> {
    match op {
        // ── acceptance.py ───────────────────────────────────────────────
        "pd_acc_own_checks" => Some((|| {
            let args = payload.get("arguments").unwrap_or(&Value::Null);
            Ok(json!(dc::acc_own_checks(args)?))
        })()),
        "pd_acc_worker_section" => Some((|| {
            let checks = vec_strings(payload, "checks");
            Ok(Value::String(dc::acc_worker_section(&checks)))
        })()),
        "pd_acc_judged" => Some((|| {
            let checks = vec_strings(payload, "checks");
            let decision = req_str(payload, "decision")?;
            let results = vec_values(payload, "results");
            Ok(Value::Array(dc::acc_judged(&checks, decision, &results)?))
        })()),
        "pd_acc_counts" => Some((|| {
            let checks_len = opt_usize(payload, "checks_len", 0);
            let results = vec_values(payload, "results");
            Ok(dc::acc_counts(checks_len, &results))
        })()),

        // ── accounting.py ───────────────────────────────────────────────
        "pd_acct_record_model_event" => Some((|| {
            let attempts = vec_values(payload, "attempts");
            let event = payload.get("event").unwrap_or(&Value::Null);
            let prior_accounts = opt_bool(payload, "prior_accounts", false);
            Ok(Value::Array(dc::acct_record_model_event(
                attempts,
                event,
                prior_accounts,
            )?))
        })()),
        "pd_acct_model_consumption" => Some((|| {
            let attempts = vec_values(payload, "attempts");
            let (obs, comp) = dc::acct_model_consumption(&attempts);
            Ok(json!([obs, comp]))
        })()),
        "pd_acct_fold_settled_models" => Some((|| {
            let holder = payload.get("holder").unwrap_or(&Value::Null);
            let retained = opt_usize(payload, "retained", 0);
            Ok(dc::acct_fold_settled_models(holder, retained))
        })()),
        "pd_acct_folded_model_event" => Some((|| {
            let holder = payload.get("holder").unwrap_or(&Value::Null);
            let event = payload.get("event").unwrap_or(&Value::Null);
            Ok(Value::Bool(dc::acct_folded_model_event(holder, event)))
        })()),
        "pd_acct_fold_settled_tools" => Some((|| {
            let holder = payload.get("holder").unwrap_or(&Value::Null);
            let phases: HashSet<String> = vec_strings(payload, "terminal_phases")
                .into_iter()
                .collect();
            let retained = opt_usize(payload, "retained", 0);
            Ok(dc::acct_fold_settled_tools(holder, &phases, retained))
        })()),
        "pd_acct_folded_tool_event" => Some((|| {
            let holder = payload.get("holder").unwrap_or(&Value::Null);
            let event = payload.get("event").unwrap_or(&Value::Null);
            Ok(Value::Bool(dc::acct_folded_tool_event(holder, event)))
        })()),
        "pd_acct_tool_operation_id" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(Value::String(dc::acct_tool_operation_id(row)))
        })()),
        "pd_acct_holder_consumption" => Some((|| {
            let holder = payload.get("holder").unwrap_or(&Value::Null);
            let (toks, reqs, comp) = dc::acct_holder_consumption(holder);
            Ok(json!([toks, reqs, comp]))
        })()),

        // ── scope.py ────────────────────────────────────────────────────
        "pd_scope_relative" => Some((|| {
            let path = payload.get("path").unwrap_or(&Value::Null);
            let pg = opt_bool(payload, "project_grant", false);
            Ok(Value::String(dc::scope_relative(path, pg)?))
        })()),
        "pd_scope_relative_allowed" => Some((|| {
            let path = payload.get("path").unwrap_or(&Value::Null);
            let prefixes = vec_values(payload, "prefixes");
            let pg = opt_bool(payload, "project_grant", false);
            Ok(Value::Bool(dc::scope_relative_allowed(path, &prefixes, pg)))
        })()),
        "pd_scope_validate_profile_rules" => Some((|| {
            let profile = payload.get("profile").unwrap_or(&Value::Null);
            Ok(Value::Bool(dc::scope_validate_profile_rules(profile)?))
        })()),
        "pd_scope_coordinator_grant_scope" => Some((|| {
            let assignment = payload.get("assignment").unwrap_or(&Value::Null);
            Ok(dc::scope_coordinator_grant_scope(assignment))
        })()),
        "pd_scope_paths" => Some((|| {
            let name = req_str(payload, "name")?;
            let args = payload.get("args").unwrap_or(&Value::Null);
            Ok(Value::Array(dc::scope_paths(name, args)?))
        })()),
        "pd_scope_granted_tools" => Some((|| {
            let profile = payload.get("profile").unwrap_or(&Value::Null);
            let coordinator = vec_strings(payload, "coordinator_catalog");
            let scheduler = vec_strings(payload, "scheduler_tools");
            let artifacts = vec_strings(payload, "artifact_tools");
            let checkpoint = req_str(payload, "checkpoint_tool")?;
            let submit = req_str(payload, "submit_tool")?;
            Ok(dc::scope_granted_tools(
                profile,
                &coordinator,
                &scheduler,
                &artifacts,
                checkpoint,
                submit,
            ))
        })()),
        "pd_scope_file_plan" => Some((|| {
            let profile = payload.get("profile").unwrap_or(&Value::Null);
            let name = req_str(payload, "name")?;
            let args = payload.get("args").unwrap_or(&Value::Null);
            let remote = opt_bool(payload, "remote_worktree", false);
            Ok(dc::scope_file_plan(profile, name, args, remote))
        })()),
        "pd_scope_file_target_check" => Some((|| {
            let path = payload.get("path").unwrap_or(&Value::Null);
            let paths = vec_values(payload, "paths");
            let read = vec_values(payload, "read_prefixes");
            let write = vec_values(payload, "write_prefixes");
            let tool = req_str(payload, "tool")?;
            let write_flag = opt_bool(payload, "write", false);
            Ok(dc::scope_file_target_check(
                path, &paths, &read, &write, tool, write_flag,
            ))
        })()),

        // ── dependencies.py ─────────────────────────────────────────────
        "pd_dep_check_graph" => Some((|| {
            let assignments = vec_values(payload, "assignments");
            let limit = opt_usize(payload, "limit", 0);
            let selected = opt_bool(payload, "selected", false);
            dc::dep_check_graph(&assignments, limit, selected)?;
            Ok(Value::Bool(true))
        })()),
        "pd_dep_combine" => Some((|| {
            let results: Vec<(String, String)> = vec_values(payload, "results")
                .into_iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    Some((
                        a.first()?.as_str()?.to_owned(),
                        a.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect();
            let (s, r) = dc::dep_combine(&results);
            Ok(json!([s, r]))
        })()),
        "pd_dep_reachable" => Some((|| {
            let assignments = vec_values(payload, "assignments");
            let starts = vec_strings(payload, "start_ids");
            let limit = opt_usize(payload, "limit", 0);
            Ok(json!(dc::dep_reachable(&assignments, &starts, limit)?))
        })()),

        // ── history.py & pending_wakes.py ───────────────────────────────
        "pd_hist_parse_cursor" => Some((|| {
            let cursor = payload.get("cursor").unwrap_or(&Value::Null);
            let prefix = req_str(payload, "prefix")?;
            dc::hist_parse_cursor(cursor, prefix)
        })()),
        "pd_hist_provenance" => Some((|| {
            let req = payload.get("request").unwrap_or(&Value::Null);
            let max_len = opt_usize(payload, "max_id_len", 128);
            dc::hist_provenance(req, max_len)
        })()),
        "pd_hist_page_cursors" => Some((|| {
            let keys = vec_strings(payload, "keys");
            let reverse = opt_bool(payload, "reverse", true);
            let after = opt_str(payload, "after").unwrap_or("");
            let has_more = opt_bool(payload, "has_more", false);
            Ok(dc::hist_page_cursors(&keys, reverse, after, has_more))
        })()),
        "pd_wake_written_entries" => Some((|| {
            let changes = vec_values(payload, "changes");
            Ok(dc::wake_written_entries(&changes)
                .map(|v| json!(v))
                .unwrap_or(Value::Null))
        })()),
        "pd_wake_key" => Some((|| {
            let owner = opt_i64(payload, "owner", 0);
            let project = req_str(payload, "project")?;
            Ok(Value::String(dc::wake_key(owner, project)))
        })()),

        // ── continuity_contract.py ──────────────────────────────────────
        "pd_contract_expand_schema" => Some((|| {
            let authorities = map_strings(payload, "authorities");
            let docs = map_values(payload, "docs");
            let domain = req_str(payload, "domain")?;
            let name = req_str(payload, "name")?;
            dcb::contract_expand_schema(&authorities, &docs, domain, name)
        })()),

        // ── scope_changes.py ────────────────────────────────────────────
        "pd_sc_inline_schema" => Some((|| {
            let contract = payload.get("contract").unwrap_or(&Value::Null);
            let name = req_str(payload, "name")?;
            dcb::sc_inline_schema(contract, name)
        })()),
        "pd_sc_query_parameters" => Some((|| {
            let contract = payload.get("contract").unwrap_or(&Value::Null);
            Ok(Value::Array(dcb::sc_query_parameters(contract)?))
        })()),
        "pd_sc_command_identity" => Some((|| {
            let repo_key = req_str(payload, "repo_key")?;
            let command_id = payload.get("command_id").unwrap_or(&Value::Null);
            let max_len = opt_usize(payload, "max_id_len", 128);
            Ok(Value::String(dcb::sc_command_identity(
                repo_key, command_id, max_len,
            )?))
        })()),
        "pd_sc_check_cancellation" => Some((|| {
            let execution = payload.get("execution").unwrap_or(&Value::Null);
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            let terms: HashSet<String> = vec_strings(payload, "terminal_statuses")
                .into_iter()
                .collect();
            dcb::sc_check_cancellation(execution, outcome, &terms)?;
            Ok(Value::Bool(true))
        })()),
        "pd_sc_append_plan" => Some((|| {
            dcb::sc_append_plan(
                payload.get("value").unwrap_or(&Value::Null),
                payload.get("request").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "tenant")?,
                req_str(payload, "subject")?,
                req_str(payload, "identity")?,
                payload.get("clock").unwrap_or(&Value::Null),
                opt_usize(payload, "max_changes", 64),
                opt_usize(payload, "max_id_len", 128),
            )
        })()),
        "pd_sc_check_extension_rules" => Some((|| {
            let terms: HashSet<String> = vec_strings(payload, "terminal_statuses")
                .into_iter()
                .collect();
            dcb::sc_check_extension_rules(
                payload.get("value").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                &terms,
                opt_usize(payload, "max_id_len", 128),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_sc_record_outcome" => Some((|| {
            let terms: HashSet<String> = vec_strings(payload, "terminal_statuses")
                .into_iter()
                .collect();
            dcb::sc_record_outcome(
                payload.get("change").cloned().unwrap_or(Value::Null),
                req_str(payload, "collection")?,
                req_str(payload, "identity")?,
                payload.get("outcome").unwrap_or(&Value::Null),
                &terms,
                opt_usize(payload, "max_id_len", 128),
            )
        })()),

        // ── request_budget.py ───────────────────────────────────────────
        "pd_budget_row" => Some((|| {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let identity = req_str(payload, "identity")?;
            Ok(dcb::budget_row(value, identity)?.clone())
        })()),
        "pd_budget_validate_policy" => Some((|| {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let request = payload.get("request").unwrap_or(&Value::Null);
            dcb::budget_validate_policy(value, request)
        })()),
        "pd_budget_account_identity" => Some((|| {
            let rev = payload.get("binding_revision").unwrap_or(&Value::Null);
            let src = payload.get("source").unwrap_or(&Value::Null);
            Ok(Value::String(dcb::budget_account_identity(rev, src)))
        })()),
        "pd_budget_usage" => Some((|| {
            let source = payload.get("source").unwrap_or(&Value::Null);
            let assignments = vec_values(payload, "assignments");
            let identity = req_str(payload, "identity")?;
            let att_map = map_values(payload, "attempts");
            Ok(dcb::budget_usage(source, &assignments, identity, &att_map))
        })()),
        "pd_budget_request_view" => Some((|| {
            let source = payload.get("source").unwrap_or(&Value::Null);
            let usage = payload.get("usage").unwrap_or(&Value::Null);
            Ok(dcb::budget_request_view(source, usage))
        })()),

        // ── publication.py ──────────────────────────────────────────────
        "pd_pub_fingerprint" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(Value::String(dcb::pub_fingerprint(row)))
        })()),
        "pd_pub_require_publishable" => Some((|| {
            let ws = payload.get("workspace").unwrap_or(&Value::Null);
            let exec_id = opt_str(payload, "executor_task_id").unwrap_or("");
            dcb::pub_require_publishable(ws, exec_id)?;
            Ok(Value::Bool(true))
        })()),
        "pd_pub_uncommitted_delivery" => Some((|| {
            let ack = payload.get("acknowledgement").unwrap_or(&Value::Null);
            let (s, r) = dcb::pub_uncommitted_delivery(ack);
            Ok(json!([s, r]))
        })()),
        "pd_pub_final_assignment_cause" => Some((|| {
            let a = payload.get("assignment").unwrap_or(&Value::Null);
            Ok(Value::String(dcb::pub_final_assignment_cause(a)))
        })()),
        "pd_pub_held_conflict" => Some((|| {
            let tid = req_str(payload, "task_id")?;
            let status = req_str(payload, "status")?;
            let cp = opt_str(payload, "checkpoint").unwrap_or("");
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            Ok(dcb::pub_held_conflict(tid, status, cp, receipt).unwrap_or(Value::Null))
        })()),
        "pd_pub_project_delivery_view" => Some((|| {
            Ok(dcb::pub_project_delivery_view(
                req_str(payload, "task_id")?,
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("receipt").unwrap_or(&Value::Null),
                payload.get("assignment").unwrap_or(&Value::Null),
                opt_bool(payload, "diagnostic", false),
                opt_bool(payload, "canonical_delivered", false),
                opt_bool(payload, "clear_auth_hold", false),
            ))
        })()),

        // ── delegation.py ───────────────────────────────────────────────
        "pd_del_check_active_scope" => Some((|| {
            Ok(dcd::del_check_active_scope(
                payload.get("scope").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                opt_bool(payload, "aborted", false),
                opt_bool(payload, "abort_event_set", false),
                opt_bool(payload, "plan_mode", false),
                opt_bool(payload, "for_budget", false),
            ))
        })()),
        "pd_del_check_synthetic" => Some(Ok(dcd::del_check_synthetic(
            opt_str(payload, "principal_kind").unwrap_or(""),
            payload.get("principal_owner").and_then(Value::as_i64),
            opt_i64(payload, "owner", 0),
            payload.get("attended").and_then(Value::as_bool),
        ))),
        "pd_del_issued_policy_check" => Some(Ok(dcd::del_issued_policy_check(
            opt_bool(payload, "has_realtime_policy", false),
            opt_bool(payload, "tools_nonempty", false),
            opt_str(payload, "coordinator_model").unwrap_or(""),
        ))),
        "pd_del_original_delegation" => Some((|| {
            let turn_id = req_str(payload, "turn_id")?;
            let attempt_id = req_str(payload, "attempt_id")?;
            let task_id = req_str(payload, "task_id")?;
            Ok(dcd::del_original_delegation(
                payload.get("current").unwrap_or(&Value::Null),
                payload.get("prior").unwrap_or(&Value::Null),
                payload.get("shared_account").unwrap_or(&Value::Null),
                payload.get("policy").unwrap_or(&Value::Null),
                turn_id,
                attempt_id,
                task_id,
            ))
        })()),
        "pd_del_original_granter" => Some((|| {
            Ok(dcd::del_original_granter(
                payload.get("current_grant").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "subject")?,
                req_str(payload, "tenant")?,
            ))
        })()),
        "pd_del_resolve_model_candidates" => Some((|| {
            Ok(dcd::del_resolve_model_candidates(
                payload.get("settings").unwrap_or(&Value::Null),
                opt_str(payload, "tier").unwrap_or("standard"),
                opt_str(payload, "role").unwrap_or("worker"),
                req_str(payload, "worker_key")?,
                req_str(payload, "fast_key")?,
                req_str(payload, "reviewer_key")?,
                req_str(payload, "session_key")?,
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "pd_del_worker_profile" => Some((|| {
            let tools = vec_strings(payload, "tools");
            let mcp = vec_strings(payload, "mcp_servers");
            // Exact write scopes are injected by the DAG task node; there is no
            // repo-root default any more. A missing field is a caller defect,
            // not an invitation to grant `["."]`.
            let write_scopes = payload
                .get("write_scopes")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ProjectError::value(
                        "write_scopes is required: inject the DAG node's exact write scopes",
                    )
                })?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            Ok(dcd::del_worker_profile(&tools, &mcp, &write_scopes))
        })()),
        "pd_del_control_record" => Some((|| {
            let target: Map<String, Value> = payload
                .get("target")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(dcd::del_control_record(
                opt_str(payload, "task_id"),
                opt_str(payload, "turn_id"),
                opt_str(payload, "principal_kind"),
                payload.get("scope").unwrap_or(&Value::Null),
                req_str(payload, "action")?,
                opt_bool(payload, "delegated", false),
                &target,
            ))
        })()),
        "pd_del_capture_policy" => Some((|| {
            Ok(dcd::del_capture_policy(
                &vec_strings(payload, "catalog_names"),
                payload.get("config").unwrap_or(&Value::Null),
                &vec_strings(payload, "denied_tools"),
                &vec_strings(payload, "policy_config_keys"),
                &vec_strings(payload, "continuation_tools"),
                payload.get("submitted_tools").unwrap_or(&Value::Null),
                &vec_strings(payload, "enabled_mcp_servers"),
            ))
        })()),
        "pd_del_answered_question" => Some((|| {
            let proj = payload.get("projection").unwrap_or(&Value::Null);
            let gid = req_str(payload, "guidance_id")?;
            Ok(dcd::del_answered_question(proj, gid))
        })()),
        "pd_del_nonhuman_message" => Some((|| {
            Ok(Value::String(dcd::del_nonhuman_message(
                opt_str(payload, "initiator").unwrap_or("unknown"),
                opt_str(payload, "refusal").unwrap_or(""),
                opt_str(payload, "delegation_code"),
                opt_str(payload, "delegation_msg"),
            )))
        })()),
        "pd_del_worker_input_brief" => Some((|| {
            let text = opt_str(payload, "text").unwrap_or("");
            Ok(dcd::del_worker_input_brief(text)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "pd_del_follow_up_input" => Some((|| {
            let inst = req_str(payload, "instruction")?;
            Ok(Value::String(dcd::del_follow_up_input(inst)))
        })()),
        "pd_del_follow_up_instruction" => Some((|| {
            let text = opt_str(payload, "text").unwrap_or("");
            Ok(dcd::del_follow_up_instruction(text)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "pd_del_successor_brief" => Some((|| {
            Ok(Value::String(dcd::del_successor_brief(
                req_str(payload, "predecessor_id")?,
                req_str(payload, "instruction")?,
                opt_str(payload, "held_checkpoint"),
            )))
        })()),
        "pd_del_superseding_rework" => Some((|| {
            dcd::del_superseding_rework(
                payload.get("recorded").unwrap_or(&Value::Null),
                payload.get("review").unwrap_or(&Value::Null),
                opt_bool(payload, "delivery_is_final", false),
            )
        })()),
        "pd_del_validate_policy_consistency" => Some((|| {
            let assignments = vec_values(payload, "assignments");
            let delegation = payload.get("delegation").unwrap_or(&Value::Null);
            dcd::del_validate_policy_consistency(&assignments, delegation)?;
            Ok(Value::Bool(true))
        })()),

        // ── continuation.py ─────────────────────────────────────────────
        "pd_cont_brief_subject" => Some((|| {
            let text = opt_str(payload, "text").unwrap_or("");
            Ok(dcd::cont_brief_subject(text)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "pd_cont_execution_status" => Some((|| {
            Ok(Value::String(dcd::cont_execution_status(
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
                opt_str(payload, "lead_hold_cause").unwrap_or("lead_hold"),
            )))
        })()),
        "pd_cont_worker_phase" => Some((|| {
            let summary = payload.get("summary").unwrap_or(&Value::Null);
            Ok(Value::String(dcd::cont_worker_phase(summary).to_owned()))
        })()),
        "pd_cont_digest" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(dcd::cont_digest(val)))
        })()),
        "pd_cont_settled_at" => Some((|| {
            let att = payload.get("attempt").unwrap_or(&Value::Null);
            Ok(json!(dcd::cont_settled_at(att)))
        })()),
        "pd_cont_ensure_open" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let sa = req_str(payload, "source_attempt")?;
            dcd::cont_ensure_open(val, sa)?;
            Ok(Value::Bool(true))
        })()),
        "pd_cont_group" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let sa = req_str(payload, "source_attempt")?;
            Ok(Value::Array(dcd::cont_group(val, sa)))
        })()),
        "pd_cont_finish_scope" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let sa = req_str(payload, "source_attempt")?;
            Ok(Value::Array(dcd::cont_finish_scope(val, sa)))
        })()),
        "pd_cont_decision" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let origin = payload.get("origin").unwrap_or(&Value::Null);
            Ok(dcd::cont_decision(val, origin))
        })()),
        "pd_cont_reworked_into_accept" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let rid = req_str(payload, "row_id")?;
            Ok(Value::Bool(dcd::cont_reworked_into_accept(val, rid)))
        })()),
        "pd_cont_worker_disposition" => Some((|| {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let row = payload.get("row").unwrap_or(&Value::Null);
            let att = payload.get("attempt").unwrap_or(&Value::Null);
            let has_out = payload.get("has_output").and_then(Value::as_bool);
            Ok(Value::String(
                dcd::cont_worker_disposition(val, row, att, has_out).to_owned(),
            ))
        })()),
        "pd_cont_unfinished_worker" => Some((|| {
            Ok(dcd::cont_unfinished_worker(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("attempt").unwrap_or(&Value::Null),
                req_str(payload, "disposition")?,
            ))
        })()),
        "pd_cont_wake_identity" => Some((|| {
            let prop = payload.get("proposal").unwrap_or(&Value::Null);
            Ok(Value::String(dcd::cont_wake_identity(prop)))
        })()),
        "pd_cont_instruction" => Some((|| {
            let asks = opt_bool(payload, "asks_human", false);
            Ok(Value::String(dcd::cont_instruction(asks)))
        })()),
        "pd_cont_due_promises_subject" => Some((|| {
            let items = vec_values(payload, "items");
            Ok(Value::String(dcd::cont_due_promises_subject(&items)))
        })()),
        "pd_cont_wake_brief" => Some((|| {
            let stored = req_str(payload, "stored")?;
            let reason = opt_str(payload, "wake_reason").unwrap_or("");
            let due_opt: Option<Vec<Value>> = payload
                .get("due_promises_iso")
                .and_then(Value::as_array)
                .cloned();
            let asks = opt_bool(payload, "asks_human", false);
            let instr = opt_str(payload, "instruction");
            Ok(Value::String(dcd::cont_wake_brief(
                stored,
                reason,
                due_opt.as_deref(),
                asks,
                instr,
            )))
        })()),
        "pd_cont_blocks_auto_retry" => Some((|| {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            let aid = req_str(payload, "attempt_id")?;
            Ok(Value::Bool(dcd::cont_blocks_auto_retry(turn, aid)))
        })()),
        "pd_cont_assemble_proposal_brief" => Some((|| {
            Ok(Value::String(dcd::cont_assemble_proposal_brief(
                req_str(payload, "reason")?,
                opt_usize(payload, "due_commitments_len", 0),
                payload.get("decision").unwrap_or(&Value::Null),
                opt_str(payload, "restarted_turn_id"),
                opt_str(payload, "restarted_why"),
                opt_bool(payload, "asks_human", false),
                opt_str(payload, "instruction"),
            )))
        })()),

        "pd_dag_compile_and_pump" => Some(crate::dag_rpc::compile_and_pump(payload)),
        "pd_dag_mark_running" => Some(crate::dag_rpc::mark_running(payload)),
        "pd_dag_step_heartbeat" => Some(crate::dag_rpc::step_heartbeat(payload)),
        "pd_dag_on_code_complete" => Some(crate::dag_rpc::on_code_complete(payload)),
        "pd_dag_on_verified" => Some(crate::dag_rpc::on_verified(payload)),
        "pd_dag_park_redline" => Some(crate::dag_rpc::park_redline(payload)),
        "pd_dag_resolve_redline" => Some(crate::dag_rpc::resolve_redline(payload)),
        "pd_dag_cancel_directive" => Some(crate::dag_rpc::cancel_directive(payload)),
        "pd_dag_watchdog_sweep" => Some(crate::dag_rpc::watchdog_sweep(payload)),
        "pd_dag_board_snapshot" => Some(crate::dag_rpc::board_snapshot(payload)),
        "pd_cont_witness_phase" => Some(Ok(crate::deep_retire_part4::pd_cont_witness_phase(
            &vec_values(payload, "states"),
            &vec_strings(payload, "withdrawn_reasons"),
            payload.get("has_withdrawn_prereq").and_then(Value::as_bool),
        ))),

        _ => None,
    }
}

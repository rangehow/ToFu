//! RPC dispatcher for Slice 6 `lib/project_dispatch/` repository, admission,
//! service, responsibilities, shared_files, recovery, and segmented ops.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::dispatch_repo_core as drc;
use crate::dispatch_repo_ext as dre;
use crate::error::{ProjectError, ProjectResult};

fn req_str<'a>(p: &'a Value, k: &str) -> ProjectResult<&'a str> {
    p.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field '{k}'")))
}

fn opt_str<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn opt_bool(p: &Value, k: &str, default: bool) -> bool {
    p.get(k).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_i64(p: &Value, k: &str, default: i64) -> i64 {
    p.get(k).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_f64(p: &Value, k: &str, default: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(default)
}

fn opt_usize(p: &Value, k: &str, default: usize) -> usize {
    p.get(k)
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(default)
}

fn vec_values(p: &Value, k: &str) -> Vec<Value> {
    p.get(k)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn vec_strings(p: &Value, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn vec_i64(p: &Value, k: &str) -> Vec<i64> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn map_values(p: &Value, k: &str) -> HashMap<String, Value> {
    p.get(k)
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

#[allow(clippy::redundant_closure_call)]
pub fn try_handle(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── responsibilities.py ─────────────────────────────────────────
        "pd_resp_digest" => Some(Ok(Value::String(dre::resp_digest(
            payload.get("value").unwrap_or(&Value::Null),
        )))),
        "pd_resp_check_record" => Some((|| {
            dre::resp_check_record(
                payload.get("value").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                opt_usize(payload, "max_rows", 128),
                opt_usize(payload, "max_bytes", 131_072),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_resp_validate_create" => Some((|| {
            Ok(Value::String(dre::resp_validate_create(
                payload.get("request").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                payload.get("tenant").unwrap_or(&Value::Null),
                req_str(payload, "project")?,
                payload.get("command_id").unwrap_or(&Value::Null),
            )?))
        })()),
        "pd_resp_project_stopped" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let sc = vec_values(payload, "scope_changes");
            Ok(Value::Bool(dre::resp_project_stopped(row, &sc)))
        })()),
        "pd_resp_settlement" => Some((|| {
            let child = payload.get("child").unwrap_or(&Value::Null);
            let exec = payload.get("execution").unwrap_or(&Value::Null);
            let cancelling = opt_bool(payload, "cancelling", false);
            Ok(Value::String(
                dre::resp_settlement(child, exec, cancelling).to_owned(),
            ))
        })()),
        "pd_resp_build_definition" => Some((|| {
            let view = payload.get("view").unwrap_or(&Value::Null);
            let project = req_str(payload, "project")?;
            Ok(dre::resp_build_definition(view, project))
        })()),
        "pd_resp_reserve_plan" => Some((|| {
            Ok(dre::resp_reserve_plan(
                payload.get("view").unwrap_or(&Value::Null),
                req_str(payload, "identity")?,
                req_str(payload, "occurrence_id")?,
                opt_bool(payload, "stopped", false),
                opt_f64(payload, "now", 0.0),
            ))
        })()),

        // ── shared_files.py ─────────────────────────────────────────────
        "pd_sf_check_record" => Some((|| {
            dre::sf_check_record(
                payload.get("value").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                payload.get("tenant").unwrap_or(&Value::Null),
                opt_usize(payload, "max_bytes", 131_072),
                opt_usize(payload, "max_path_bytes", 1024),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_sf_parse_cursor" => Some((|| {
            let idx = dre::sf_parse_cursor(
                payload.get("cursor").unwrap_or(&Value::Null),
                req_str(payload, "repo_key")?,
                payload.get("tenant").unwrap_or(&Value::Null),
                opt_i64(payload, "version", 0),
                opt_usize(payload, "total_entries", 0),
            )?;
            Ok(json!(idx))
        })()),
        "pd_sf_next_cursor" => Some((|| {
            let next = dre::sf_next_cursor(
                req_str(payload, "repo_key")?,
                payload.get("tenant").unwrap_or(&Value::Null),
                opt_i64(payload, "version", 0),
                opt_usize(payload, "end", 0),
                opt_usize(payload, "total_entries", 0),
            );
            Ok(next.map(Value::String).unwrap_or(Value::Null))
        })()),
        "pd_sf_find_reference" => Some((|| {
            dre::sf_find_reference(
                payload.get("value").unwrap_or(&Value::Null),
                payload.get("reference").unwrap_or(&Value::Null),
            )
        })()),

        // ── recovery.py ─────────────────────────────────────────────────
        "pd_rec_filter_reason" => Some((|| {
            let affected: Option<HashSet<String>> = payload
                .get("affected")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
            let r = dre::rec_filter_reason(
                payload.get("assignment").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                opt_str(payload, "recipient_id"),
                opt_bool(payload, "coordinator_only", false),
                affected.as_ref(),
            );
            Ok(Value::String(r.to_owned()))
        })()),
        "pd_rec_post_filter_skip_reason" => Some((|| {
            Ok(Value::String(dre::rec_post_filter_skip_reason(
                payload.get("assignment").unwrap_or(&Value::Null),
                payload.get("resume").unwrap_or(&Value::Null),
                opt_f64(payload, "now", 0.0),
            )))
        })()),
        "pd_rec_affected_dependents" => Some((|| {
            let rows = vec_values(payload, "rows");
            let prereq = req_str(payload, "prerequisite_id")?;
            Ok(json!(dre::rec_affected_dependents(&rows, prereq)))
        })()),
        "pd_rec_log_level" => Some((|| {
            let has_exec = opt_bool(payload, "has_execution", false);
            let reason = opt_str(payload, "reason").unwrap_or("");
            Ok(Value::String(
                dre::rec_log_level(has_exec, reason).to_owned(),
            ))
        })()),
        "pd_rec_referenced_grants" => Some((|| {
            let rows = vec_values(payload, "rows");
            let cid = req_str(payload, "conversation_id")?;
            let ts = opt_f64(payload, "timestamp", 0.0);
            Ok(Value::Array(dre::rec_referenced_grants(&rows, cid, ts)))
        })()),

        // ── segmented.py ────────────────────────────────────────────────
        "pd_seg_key" => Some((|| {
            Ok(Value::String(dre::seg_key(req_str(payload, "identity")?)))
        })()),
        "pd_seg_recovery_metadata" => Some(Ok(dre::seg_recovery_metadata(
            payload.get("request").unwrap_or(&Value::Null),
        ))),
        "pd_seg_recovery_candidates" => Some((|| {
            let page = vec_values(payload, "page");
            let mut seen: HashSet<String> = vec_strings(payload, "seen").into_iter().collect();
            let cands =
                dre::seg_recovery_candidates(&page, opt_str(payload, "recipient_key"), &mut seen)?;
            let mut seen_list: Vec<String> = seen.into_iter().collect();
            seen_list.sort();
            Ok(json!({"candidates": cands, "seen": seen_list}))
        })()),
        "pd_seg_validate_head" => Some((|| {
            let ok = dre::seg_validate_head(
                payload.get("row").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                req_str(payload, "spec_format")?,
                req_str(payload, "format_str")?,
            )?;
            Ok(Value::Bool(ok))
        })()),
        "pd_seg_build_changes" => Some((|| {
            let changes = dre::seg_build_changes(
                req_str(payload, "field")?,
                payload.get("row").unwrap_or(&Value::Null),
                opt_i64(payload, "sequence", 1),
                opt_i64(payload, "version", 0),
                opt_bool(payload, "is_new", true),
                payload.get("metadata").unwrap_or(&Value::Null),
            );
            Ok(Value::Array(changes))
        })()),
        "pd_seg_plan_commit" => Some((|| {
            let docs = map_values(payload, "snapshot_docs");
            let fences: Vec<(String, String)> = vec_values(payload, "fence_docs")
                .into_iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    Some((
                        a.first()?.as_str()?.to_owned(),
                        a.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect();
            dre::seg_plan_commit(
                payload.get("original").unwrap_or(&Value::Null),
                payload.get("value").unwrap_or(&Value::Null),
                payload.get("snapshot_head").unwrap_or(&Value::Null),
                &docs,
                &fences,
            )
        })()),

        // ── service.py ──────────────────────────────────────────────────
        "pd_svc_validate_bound_exec" => Some((|| {
            drc::svc_validate_bound_exec(
                payload.get("turn").unwrap_or(&Value::Null),
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("association").unwrap_or(&Value::Null),
                req_str(payload, "recipient_id")?,
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_svc_project_result" => Some(Ok(drc::svc_project_result(
            payload.get("projection").unwrap_or(&Value::Null),
            opt_bool(payload, "coordinator", false),
            payload.get("model_fallback"),
        ))),
        "pd_svc_build_view" => Some(Ok(drc::svc_build_view(
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("execution").unwrap_or(&Value::Null),
            payload.get("delivery").unwrap_or(&Value::Null),
            payload.get("dependency_states").filter(|v| !v.is_null()),
            payload.get("acceptance_counts").filter(|v| !v.is_null()),
            opt_bool(payload, "previews_mode", false),
            opt_bool(payload, "coordinator_mode", false),
        ))),
        "pd_svc_check_rework" => Some((|| {
            drc::svc_check_rework(
                payload.get("rework_of").unwrap_or(&Value::Null),
                payload.get("predecessor").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        })()),

        // ── admission.py ────────────────────────────────────────────────
        "pd_adm_asks_human" => Some(Ok(Value::Bool(drc::adm_asks_human(
            payload.get("profile").unwrap_or(&Value::Null),
        )))),
        "pd_adm_execution_limits" => Some(Ok(drc::adm_execution_limits(
            payload.get("assignment").unwrap_or(&Value::Null),
        ))),
        "pd_adm_unbounded_dispatch" => Some(Ok(Value::Bool(drc::adm_unbounded_dispatch(
            payload.get("assignment").unwrap_or(&Value::Null),
        )))),
        "pd_adm_is_dispatch_task" => Some(Ok(Value::Bool(drc::adm_is_dispatch_task(
            opt_bool(payload, "has_key_in_config", false),
            opt_bool(payload, "has_binding_on_task", false),
            payload.get("principal_payload").unwrap_or(&Value::Null),
        )))),
        "pd_adm_check_owned_workspace" => Some((|| {
            let repos = vec_values(payload, "exec_repos");
            Ok(Value::Bool(drc::adm_check_owned_workspace(
                payload.get("row").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
                req_str(payload, "work_id")?,
                req_str(payload, "project_root")?,
                opt_str(payload, "cfg_project_path"),
                &repos,
            )))
        })()),
        "pd_adm_request_selection" => Some((|| {
            Ok(drc::adm_request_selection(
                payload.get("accepted").unwrap_or(&Value::Null),
                payload.get("normalized_flags").unwrap_or(&Value::Null),
                req_str(payload, "model")?,
                payload.get("composer_route").unwrap_or(&Value::Null),
            ))
        })()),
        "pd_adm_validate_restored_config" => Some((|| {
            let rf = vec_strings(payload, "reasoning_fields");
            Ok(drc::adm_validate_restored_config(
                payload.get("config").unwrap_or(&Value::Null),
                payload.get("binding").unwrap_or(&Value::Null),
                payload.get("assignment").unwrap_or(&Value::Null),
                opt_bool(payload, "model_admitted", false),
                opt_bool(payload, "has_task", false),
                &rf,
            ))
        })()),
        "pd_adm_validate_task_binding" => Some(Ok(drc::adm_validate_task_binding(
            payload.get("task_fields").unwrap_or(&Value::Null),
            payload.get("principal_payload").unwrap_or(&Value::Null),
            opt_bool(payload, "attended", false),
            payload.get("binding").unwrap_or(&Value::Null),
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("attempt"),
            opt_bool(payload, "check_attempt", false),
            opt_bool(payload, "check_account", false),
            opt_bool(payload, "has_account", false),
            opt_bool(payload, "account_bound", false),
        ))),
        "pd_adm_model_admitted_gate" => Some((|| {
            let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(
                drc::adm_model_admitted_gate(
                    payload.get("model").unwrap_or(&Value::Null),
                    payload.get("request_model").unwrap_or(&Value::Null),
                    mode,
                )
                .to_owned(),
            ))
        })()),
        "pd_adm_turn_dispatch_matches" => Some((|| {
            Ok(Value::Bool(drc::adm_turn_dispatch_matches(
                payload.get("assignment").unwrap_or(&Value::Null),
                req_str(payload, "conversation_id")?,
                payload.get("turn_id").unwrap_or(&Value::Null),
            )))
        })()),
        "pd_adm_bind_account_plan" => Some((|| {
            drc::adm_bind_account_plan(
                payload.get("assigned").unwrap_or(&Value::Null),
                payload.get("binding").unwrap_or(&Value::Null),
                payload.get("config").unwrap_or(&Value::Null),
                req_str(payload, "follow_up_key")?,
            )
        })()),
        "pd_adm_check_continued_predecessor" => Some((|| {
            let live = vec_strings(payload, "live_statuses");
            drc::adm_check_continued_predecessor(
                payload.get("predecessor").unwrap_or(&Value::Null),
                payload.get("resume").unwrap_or(&Value::Null),
                payload.get("execution").unwrap_or(&Value::Null),
                req_str(payload, "recipient_id")?,
                opt_bool(payload, "is_follow_up", false),
                &live,
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_adm_record_model_occurrence" => Some(Ok(drc::adm_record_model_occurrence(
            payload.get("assignment").unwrap_or(&Value::Null),
            payload.get("event").unwrap_or(&Value::Null),
            opt_i64(payload, "binding_revision", 0),
            opt_bool(payload, "limited", false),
            opt_usize(payload, "retained", 32),
        ))),
        "pd_adm_record_tool_occurrence" => Some((|| {
            let granted = vec_strings(payload, "granted_tools");
            let active = vec_i64(payload, "active_tools");
            let term = vec_strings(payload, "terminal_tool_phases");
            Ok(drc::adm_record_tool_occurrence(
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("selected").unwrap_or(&Value::Null),
                opt_i64(payload, "binding_revision", 0),
                req_str(payload, "account_nonce")?,
                &granted,
                &active,
                opt_bool(payload, "limited", false),
                &term,
                opt_usize(payload, "retained", 32),
            ))
        })()),
        "pd_adm_unconfirmed_effect_message" => {
            Some(Ok(Value::String(drc::adm_unconfirmed_effect_message(
                payload.get("row").unwrap_or(&Value::Null),
                opt_str(payload, "turn_id"),
                opt_bool(payload, "repeatable_exempt", false),
            ))))
        }
        "pd_adm_settle_interrupted_tools" => Some((|| {
            let term = vec_strings(payload, "terminal_tool_phases");
            Ok(drc::adm_settle_interrupted_tools(
                payload.get("row").unwrap_or(&Value::Null),
                req_str(payload, "work_id")?,
                opt_bool(payload, "fold", false),
                &term,
                opt_usize(payload, "retained", 32),
            ))
        })()),
        "pd_adm_acknowledge_tool_effect" => Some((|| {
            Ok(drc::adm_acknowledge_tool_effect(
                payload.get("row").unwrap_or(&Value::Null),
                req_str(payload, "operation_id")?,
            ))
        })()),
        "pd_adm_continuation_watermarks" => Some(Ok(drc::adm_continuation_watermarks(
            payload.get("assigned").unwrap_or(&Value::Null),
        ))),

        // ── repository.py ───────────────────────────────────────────────
        "pd_repo_continuation_gap" => Some((|| {
            Ok(Value::String(drc::repo_continuation_gap(
                payload.get("previous").unwrap_or(&Value::Null),
                payload.get("predecessor").unwrap_or(&Value::Null),
                payload.get("successor").unwrap_or(&Value::Null),
                req_str(payload, "recipient")?,
                req_str(payload, "turn_id")?,
                req_str(payload, "attempt_id")?,
                req_str(payload, "task_id")?,
            )))
        })()),
        "pd_repo_batch_assignment_id" => Some((|| {
            Ok(Value::String(drc::repo_batch_assignment_id(
                req_str(payload, "batch_id")?,
                opt_usize(payload, "ordinal", 0),
            )?))
        })()),
        "pd_repo_batch_requests_derive" => Some((|| {
            Ok(Value::Array(drc::repo_batch_requests_derive(
                payload.get("request").unwrap_or(&Value::Null),
            )?))
        })()),
        "pd_repo_evidence_owner_matches" => {
            Some(Ok(Value::Bool(drc::repo_evidence_owner_matches(
                payload.get("value").unwrap_or(&Value::Null),
                opt_i64(payload, "owner", 0),
            ))))
        }
        "pd_repo_stop_key" => Some((|| {
            Ok(Value::String(drc::repo_stop_key(
                opt_i64(payload, "owner", 0),
                req_str(payload, "conversation_id")?,
            )?))
        })()),
        "pd_repo_command_identity" => Some((|| {
            Ok(Value::String(drc::repo_command_identity(
                req_str(payload, "namespace")?,
                req_str(payload, "repo_key")?,
                req_str(payload, "command_id")?,
            )?))
        })()),
        "pd_repo_batch_identity" => Some((|| {
            Ok(Value::String(drc::repo_batch_identity(
                req_str(payload, "namespace")?,
                req_str(payload, "repo_key")?,
                req_str(payload, "command_id")?,
            )?))
        })()),
        "pd_repo_admission_dict" => Some((|| {
            Ok(drc::repo_admission_dict(
                opt_i64(payload, "owner", 0),
                req_str(payload, "project")?,
                payload.get("assignment").unwrap_or(&Value::Null),
            ))
        })()),
        "pd_repo_check_record_semantics" => Some((|| {
            drc::repo_check_record_semantics(
                payload.get("value").unwrap_or(&Value::Null),
                req_str(payload, "project")?,
                opt_i64(payload, "owner", 0),
                payload.get("binding").unwrap_or(&Value::Null),
                opt_bool(payload, "segmented", false),
                opt_usize(payload, "assignments_limit", 1024),
                opt_usize(payload, "batches_limit", 256),
                opt_usize(payload, "dep_graph_limit", 1024),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_repo_check_batches" => Some((|| {
            drc::repo_check_batches(
                payload.get("value").unwrap_or(&Value::Null),
                req_str(payload, "project")?,
                opt_bool(payload, "segmented", false),
                opt_usize(payload, "batches_limit", 256),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_repo_check_update_immutability" => Some((|| {
            drc::repo_check_update_immutability(
                payload.get("original").unwrap_or(&Value::Null),
                payload.get("value").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        })()),
        "pd_repo_check_wake_predecessor" => Some((|| {
            let res = drc::repo_check_wake_predecessor(
                payload.get("assignment").unwrap_or(&Value::Null),
                payload.get("prior").unwrap_or(&Value::Null),
                opt_str(payload, "turn_current_attempt"),
            )?;
            Ok(res.map(Value::String).unwrap_or(Value::Null))
        })()),
        "pd_repo_validate_publication_checks" => Some((|| {
            Ok(drc::repo_validate_publication_checks(
                payload.get("row").unwrap_or(&Value::Null),
                opt_i64(payload, "binding_revision", 0),
                opt_i64(payload, "owner", 0),
                req_str(payload, "task_id")?,
                req_str(payload, "workspace_task_id")?,
                payload.get("attempt").unwrap_or(&Value::Null),
                payload.get("turn").unwrap_or(&Value::Null),
                payload.get("model_ctx_rev").unwrap_or(&Value::Null),
                payload.get("blocking_tool"),
            ))
        })()),
        "pd_repo_record_review_apply" => Some((|| {
            drc::repo_record_review_apply(
                payload.get("assignment").unwrap_or(&Value::Null),
                req_str(payload, "decision")?,
                req_str(payload, "note")?,
                opt_i64(payload, "result_revision", 0),
                opt_i64(payload, "expected_revision", 0),
            )
        })()),
        "pd_repo_request_publication_apply" => Some((|| {
            drc::repo_request_publication_apply(
                payload.get("assignment").unwrap_or(&Value::Null),
                opt_i64(payload, "expected_revision", 0),
                opt_i64(payload, "result_revision", 0),
                req_str(payload, "expected_checkpoint_sha")?,
                req_str(payload, "subject_id")?,
                opt_f64(payload, "now", 0.0),
            )
        })()),

        _ => None,
    }
}

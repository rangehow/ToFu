//! Wave 4B-2 heavy subsystem RPC router (`landing_ops_core`,
//! `proc_pycache_core`, `undo_intents_core`, `workspace_lease_core`).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::ProjectResult;
use crate::landing_ops_core;
use crate::proc_pycache_core;
use crate::rpc_part2::{opt_bool, opt_i64, opt_str, req_str, vec_strings};
use crate::undo_intents_core;
use crate::workspace_lease_core;

fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_i64(payload: &Value, key: &str) -> Vec<i64> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn set_strings(payload: &Value, key: &str) -> HashSet<String> {
    vec_strings(payload, key).into_iter().collect()
}

fn map_string_string(payload: &Value, key: &str) -> HashMap<String, String> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn vec_pairs(payload: &Value, key: &str) -> Vec<(String, String)> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    Some((
                        pair.first()?.as_str()?.to_owned(),
                        pair.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn opt_entry_pair<'a>(payload: &'a Value, key: &str) -> Option<(&'a str, &'a str)> {
    let obj = payload.get(key)?.as_object()?;
    Some((obj.get("mode")?.as_str()?, obj.get("oid")?.as_str()?))
}

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_op_part2_heavy2(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── checkout_landing ────────────────────────────────────────────────
        "cl_parse_ls_tree_entries" => Some((|| {
            Ok(landing_ops_core::cl_parse_ls_tree_entries(req_str(
                payload, "stdout",
            )?))
        })()),
        "cl_parse_cat_file_batch" => Some((|| {
            landing_ops_core::cl_parse_cat_file_batch(
                req_str(payload, "raw_b64")?,
                &vec_strings(payload, "keys"),
            )
        })()),
        "cl_read_current" => Some((|| {
            landing_ops_core::cl_read_current(
                req_str(payload, "top")?,
                req_str(payload, "path")?,
                opt_bool(payload, "read", true),
            )
        })()),
        "cl_apply_steps" => Some((|| {
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            landing_ops_core::cl_apply_steps(
                req_str(payload, "top")?,
                &steps,
                opt_i64(payload, "pid", 0).max(0) as u32,
            )?;
            Ok(Value::Bool(true))
        })()),
        "cl_index_records" => Some((|| {
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(landing_ops_core::cl_index_records(
                &steps,
                opt_i64(payload, "oid_length", 40).max(0) as usize,
            )))
        })()),
        "cl_classify_step" => Some((|| {
            Ok(landing_ops_core::cl_classify_step(
                opt_entry_pair(payload, "old"),
                opt_entry_pair(payload, "new"),
                opt_entry_pair(payload, "current"),
                opt_bool(payload, "is_vite", false),
            ))
        })()),

        // ── branch_landing ──────────────────────────────────────────────────
        "bl_parse_blobs_batch" => Some((|| {
            landing_ops_core::bl_parse_blobs_batch(
                req_str(payload, "raw_b64")?,
                &vec_strings(payload, "unique_oids"),
            )
        })()),
        "bl_sanity_candidates" => Some((|| {
            Ok(Value::Array(landing_ops_core::bl_sanity_candidates(
                req_str(payload, "diff_stdout")?,
            )))
        })()),
        "bl_blob_defect_check" => Some((|| {
            landing_ops_core::bl_blob_defect_check(
                req_str(payload, "path")?,
                req_str(payload, "data_b64")?,
            )
        })()),
        "bl_open_holders" => Some((|| {
            Ok(landing_ops_core::bl_open_holders(req_str(payload, "path")?)
                .map(|v| json!(v))
                .unwrap_or(Value::Null))
        })()),
        "bl_busy_lock_decision" => Some((|| {
            let pre_holders = payload.get("holders").map(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(
                        v.as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default(),
                    )
                }
            });
            Ok(landing_ops_core::bl_busy_lock_decision(
                req_str(payload, "lock_path")?,
                opt_f64(payload, "now_s", 0.0),
                payload.get("initial_ino").and_then(Value::as_u64),
                payload.get("initial_mtime_ns").and_then(Value::as_i64),
                payload.get("initial_mtime_s").and_then(Value::as_f64),
                pre_holders,
            ))
        })()),
        "bl_commit_message" => Some((|| {
            Ok(Value::String(landing_ops_core::bl_commit_message(
                req_str(payload, "label")?,
                req_str(payload, "target")?,
                opt_bool(payload, "is_branch", true),
                opt_str(payload, "owner").unwrap_or(""),
                opt_i64(payload, "owner_user_id", 0),
            )))
        })()),
        "bl_is_retriable" => Some((|| {
            Ok(Value::Bool(landing_ops_core::bl_is_retriable(
                opt_bool(payload, "is_verification_regressed", false),
                req_str(payload, "reason")?,
            )))
        })()),
        "bl_format_sweep_notes" => Some((|| {
            Ok(json!(landing_ops_core::bl_format_sweep_notes(
                payload.get("result").unwrap_or(&Value::Null)
            )))
        })()),
        "bl_format_cli_lines" => Some((|| {
            Ok(json!(landing_ops_core::bl_format_cli_lines(
                payload.get("result").unwrap_or(&Value::Null)
            )))
        })()),

        // ── merge_queue ─────────────────────────────────────────────────────
        "mq_read_doc" => Some((|| {
            landing_ops_core::mq_read_doc(req_str(payload, "path")?)
        })()),
        "mq_atomic_write" => Some((|| {
            landing_ops_core::mq_atomic_write(
                req_str(payload, "path")?,
                payload.get("payload").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        })()),
        "mq_build_submit_record" => Some((|| {
            Ok(landing_ops_core::mq_build_submit_record(
                payload.get("old").unwrap_or(&Value::Null),
                req_str(payload, "branch")?,
                opt_str(payload, "checkout").unwrap_or(""),
                opt_str(payload, "owner").unwrap_or(""),
                opt_i64(payload, "owner_user_id", 0),
                req_str(payload, "source")?,
                opt_str(payload, "trunk").unwrap_or(""),
                opt_str(payload, "reason").unwrap_or(""),
                req_str(payload, "fingerprint")?,
                opt_i64(payload, "now", 0),
            ))
        })()),
        "mq_shape_record" => Some((|| {
            Ok(landing_ops_core::mq_shape_record(
                payload.get("record").unwrap_or(&Value::Null),
                req_str(payload, "branch")?,
            ))
        })()),
        "mq_summary_rows" => Some((|| {
            let empty = serde_json::Map::new();
            let recs = payload
                .get("records")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Array(landing_ops_core::mq_summary_rows(
                recs,
                opt_i64(payload, "now", 0),
            )))
        })()),
        "mq_process_result_decision" => Some((|| {
            Ok(landing_ops_core::mq_process_result_decision(
                payload.get("result").unwrap_or(&Value::Null),
                req_str(payload, "trunk")?,
                req_str(payload, "source")?,
                req_str(payload, "repo_top")?,
            ))
        })()),

        // ── lanes & stale_residue ───────────────────────────────────────────
        "ln_move_checkout" => Some((|| {
            landing_ops_core::ln_move_checkout(req_str(payload, "old")?, req_str(payload, "new")?)
        })()),
        "ln_free_path" => Some((|| {
            Ok(Value::String(landing_ops_core::ln_free_path(
                req_str(payload, "root")?,
                req_str(payload, "slug")?,
            )))
        })()),
        "ln_unreachable_spares" => Some((|| {
            Ok(json!(landing_ops_core::ln_unreachable_spares(
                &vec_strings(payload, "parents"),
                req_str(payload, "current_real")?,
                req_str(payload, "spare_prefix")?,
            )))
        })()),
        "sr_match_discarded_batch" => Some((|| {
            let discarded = payload
                .get("discarded")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Array(landing_ops_core::sr_match_discarded_batch(
                &vec_strings(payload, "candidate_paths"),
                &map_string_string(payload, "candidate_oids"),
                &discarded,
                req_str(payload, "batch_stdout")?,
            )))
        })()),
        "sr_replace_file" => Some((|| {
            landing_ops_core::sr_replace_file(
                req_str(payload, "target")?,
                req_str(payload, "data_b64")?,
                opt_bool(payload, "executable", false),
                opt_i64(payload, "pid", 0).max(0) as u32,
            )?;
            Ok(Value::Bool(true))
        })()),

        // ── process_group ───────────────────────────────────────────────────
        "pg_read_process_fields" => Some((|| match proc_pycache_core::pg_read_process_fields(
            opt_i64(payload, "pid", 0),
        )? {
            Some(fields) => Ok(json!({"found": true, "fields": fields})),
            None => Ok(json!({"found": false})),
        })()),
        "pg_descendant_pids" => Some((|| {
            Ok(json!(proc_pycache_core::pg_descendant_pids(
                opt_i64(payload, "root_pid", 0),
                opt_bool(payload, "use_children_files", true),
            )))
        })()),
        "pg_scan_group_live_members" => Some((|| {
            Ok(proc_pycache_core::pg_scan_group_live_members(
                opt_i64(payload, "pgid", 0),
                opt_str(payload, "proc_root").unwrap_or("/proc"),
            ))
        })()),
        "pg_escaped_descendant_groups" => Some((|| {
            Ok(json!(proc_pycache_core::pg_escaped_descendant_groups(
                opt_i64(payload, "leader_pid", 0),
                opt_i64(payload, "pgid", 0),
                opt_i64(payload, "current_pgrp", 0),
                opt_str(payload, "birth"),
                opt_bool(payload, "use_children_files", true),
            )))
        })()),

        // ── foreground_command_records ──────────────────────────────────────
        "fcr_write_record" => Some((|| {
            proc_pycache_core::fcr_write_record(
                req_str(payload, "root")?,
                req_str(payload, "path")?,
                payload.get("record").unwrap_or(&Value::Null),
            )?;
            Ok(Value::Bool(true))
        })()),
        "fcr_list_records" => Some((|| {
            Ok(Value::Array(proc_pycache_core::fcr_list_records(req_str(
                payload, "root",
            )?)?))
        })()),
        "fcr_classify_owner" => Some((|| {
            Ok(Value::String(
                proc_pycache_core::fcr_classify_owner(
                    payload.get("owner").unwrap_or(&Value::Null),
                    payload.get("current").unwrap_or(&Value::Null),
                )
                .to_owned(),
            ))
        })()),
        "fcr_leader_state" => Some((|| {
            Ok(Value::String(
                proc_pycache_core::fcr_leader_state(
                    opt_i64(payload, "pid", 0),
                    req_str(payload, "token")?,
                )
                .to_owned(),
            ))
        })()),
        "fcr_surviving" => Some((|| {
            Ok(Value::Array(proc_pycache_core::fcr_surviving(
                req_str(payload, "root")?,
                opt_str(payload, "conv_id").unwrap_or(""),
                &vec_strings(payload, "tool_call_ids"),
            )?))
        })()),

        // ── python_bytecode_cache ───────────────────────────────────────────
        "pyc_resolve_interpreter" => Some((|| {
            Ok(proc_pycache_core::pyc_resolve_interpreter(
                req_str(payload, "executable")?,
                req_str(payload, "cwd")?,
                opt_str(payload, "path_env").unwrap_or(""),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "pyc_validate_cache_root" => Some((|| {
            Ok(proc_pycache_core::pyc_validate_cache_root(
                req_str(payload, "cache_root")?,
                req_str(payload, "tempdir")?,
                req_str(payload, "home")?,
                req_str(payload, "cwd")?,
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "pyc_ensure_private_dir" => Some((|| {
            proc_pycache_core::pyc_ensure_private_dir(
                req_str(payload, "path")?,
                opt_i64(payload, "uid", 0).max(0) as u32,
            )?;
            Ok(Value::Bool(true))
        })()),
        "pyc_contains_bytecode" => Some((|| {
            Ok(Value::Bool(proc_pycache_core::pyc_contains_bytecode(
                req_str(payload, "prefix")?,
                opt_i64(payload, "max_entries", 10_000).max(0) as usize,
            )))
        })()),
        "pyc_has_seeded_marker" => Some((|| {
            Ok(Value::Bool(proc_pycache_core::pyc_has_seeded_marker(
                req_str(payload, "namespace")?,
            )))
        })()),
        "pyc_touch_marker" => Some((|| {
            proc_pycache_core::pyc_touch_marker(req_str(payload, "path")?)?;
            Ok(Value::Bool(true))
        })()),

        // ── undo_payloads & write_intents ───────────────────────────────────
        "up_validate_reference" => Some((|| {
            undo_intents_core::up_validate_reference(payload.get("value").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        })()),
        "up_read_payload" => Some((|| {
            undo_intents_core::up_read_payload(
                req_str(payload, "session_dir")?,
                payload.get("reference").unwrap_or(&Value::Null),
            )
        })()),
        "up_plan_compaction" => Some((|| {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            undo_intents_core::up_plan_compaction(
                &records,
                opt_i64(payload, "buffer_budget", 4 * 1024 * 1024).max(1) as usize,
            )
        })()),
        "up_removed_packs" => Some((|| {
            let before = payload
                .get("before")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let after = payload
                .get("after")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(json!(undo_intents_core::up_removed_packs(&before, &after)))
        })()),
        "up_scan_orphan_candidates" => Some((|| {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(undo_intents_core::up_scan_orphan_candidates(
                req_str(payload, "session_dir")?,
                &records,
                opt_f64(payload, "now_s", 0.0),
                opt_f64(payload, "min_age_s", 60.0),
            ))
        })()),
        "wi_validate_relative_path" => Some((|| {
            Ok(Value::String(undo_intents_core::wi_validate_relative_path(
                payload.get("value").unwrap_or(&Value::Null),
            )?))
        })()),
        "wi_validate_record" => Some((|| {
            undo_intents_core::wi_validate_record(payload.get("record").unwrap_or(&Value::Null))?;
            Ok(Value::Bool(true))
        })()),
        "wi_digest_b64" => Some((|| {
            Ok(Value::String(undo_intents_core::wi_digest_b64(req_str(
                payload, "data_b64",
            )?)?))
        })()),
        "wi_classify_decision" => Some((|| {
            let cur_ident = payload.get("current_identity").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(vec_i64(payload, "current_identity"))
                }
            });
            let stg_ident = payload.get("stage_identity").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(vec_i64(payload, "stage_identity"))
                }
            });
            let res = undo_intents_core::wi_classify_decision(
                payload.get("record").unwrap_or(&Value::Null),
                opt_str(payload, "current_b64"),
                cur_ident.as_deref(),
                opt_str(payload, "stage_b64"),
                stg_ident.as_deref(),
            )?;
            Ok(Value::String(res.to_owned()))
        })()),

        // ── workspace_lease_core ────────────────────────────────────────────
        "wl_binding_at_root" => Some((|| {
            Ok(
                workspace_lease_core::binding_at_root(Path::new(req_str(payload, "root")?))?
                    .unwrap_or(Value::Null),
            )
        })()),
        "wl_checkout_binding" => Some((|| {
            Ok(
                workspace_lease_core::checkout_binding(req_str(payload, "path")?)?
                    .unwrap_or(Value::Null),
            )
        })()),
        "wl_checkout_chain" => Some((|| {
            Ok(Value::Array(workspace_lease_core::checkout_chain(
                req_str(payload, "path")?,
            )?))
        })()),
        "wl_lease_claim_order" => Some((|| {
            workspace_lease_core::lease_claim_order(
                req_str(payload, "scope")?,
                req_str(payload, "path")?,
                req_str(payload, "neutral_ns")?,
            )
        })()),
        "wl_is_source_workspace_path" => Some((|| {
            Ok(Value::Bool(workspace_lease_core::is_source_workspace_path(
                req_str(payload, "path")?,
                &set_strings(payload, "forbidden_roots"),
            )?))
        })()),
        "wl_check_lease_namespace" => Some((|| {
            Ok(Value::Bool(workspace_lease_core::check_lease_namespace(
                req_str(payload, "target")?,
                req_str(payload, "namespace")?,
                opt_bool(payload, "tree", false),
            )))
        })()),
        "wl_check_file_identity_metadata" => Some((|| {
            Ok(Value::Bool(
                workspace_lease_core::check_file_identity_metadata(req_str(payload, "target")?),
            ))
        })()),
        "wl_regular_file_destination" => Some((|| {
            Ok(Value::Bool(workspace_lease_core::regular_file_destination(
                req_str(payload, "target")?,
            )))
        })()),
        "wl_tree_target_node" => Some((|| {
            Ok(
                workspace_lease_core::tree_target_node(req_str(payload, "target")?)?
                    .unwrap_or(Value::Null),
            )
        })()),
        "wl_physical_claim_plan" => Some((|| {
            Ok(workspace_lease_core::physical_claim_plan(
                &vec_pairs(payload, "claims"),
                req_str(payload, "neutral_ns")?,
                &set_strings(payload, "forbidden_roots"),
            ))
        })()),
        "wl_bounded_identifier" => Some((|| {
            Ok(Value::String(workspace_lease_core::bounded_identifier(
                opt_str(payload, "value").unwrap_or(""),
            )))
        })()),
        "wl_describe_request" => Some((|| {
            Ok(workspace_lease_core::describe_request(
                &vec_pairs(payload, "claims"),
                opt_str(payload, "purpose").unwrap_or(""),
            ))
        })()),
        "wl_path_label" => Some((|| {
            Ok(Value::String(workspace_lease_core::path_label(req_str(
                payload, "path",
            )?)))
        })()),
        "wl_request_label" => Some((|| {
            Ok(Value::String(workspace_lease_core::request_label(
                payload.get("request").unwrap_or(&Value::Null),
                opt_bool(payload, "full_paths", false),
            )))
        })()),
        "wl_lease_domain" => Some((|| {
            let (d, p) = workspace_lease_core::lease_domain(req_str(payload, "root")?);
            Ok(json!([d, p]))
        })()),
        "wl_lock_root_label" => Some((|| {
            let (d, l) = workspace_lease_core::lock_root_label(req_str(payload, "root")?);
            Ok(json!([d, l]))
        })()),
        "wl_holder_fields" => Some((|| {
            Ok(Value::String(workspace_lease_core::holder_fields(
                payload.get("holder").unwrap_or(&Value::Null),
                opt_bool(payload, "show_command", false),
                opt_f64(payload, "now", 0.0),
            )))
        })()),
        "wl_holder_summary" => Some((|| {
            let blockers = payload
                .get("blockers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let viewer = payload.get("viewer").filter(|v| v.is_object());
            Ok(Value::String(workspace_lease_core::holder_summary(
                &blockers,
                viewer,
                opt_f64(payload, "now", 0.0),
            )))
        })()),
        "wl_busy_message" => Some((|| {
            let blockers = payload
                .get("blockers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let viewer = payload.get("viewer").filter(|v| v.is_object());
            Ok(Value::String(workspace_lease_core::busy_message(
                req_str(payload, "root")?,
                req_str(payload, "active")?,
                &blockers,
                viewer,
                opt_f64(payload, "now", 0.0),
            )))
        })()),
        "wl_queued_ahead_owner" => Some((|| {
            let queued = payload
                .get("queued")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let holders = payload
                .get("holders")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(workspace_lease_core::queued_ahead_owner(
                &queued,
                &holders,
                opt_i64(payload, "thread_id", 0),
                req_str(payload, "mode")?,
                opt_f64(payload, "now", 0.0),
                opt_f64(payload, "max_holder_age", 2.0),
            )
            .map(|o| json!(o))
            .unwrap_or(Value::Null))
        })()),
        "wl_try_acquire_decision" => Some((|| {
            let queued = payload
                .get("queued")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let holders = payload
                .get("holders")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let acq = payload.get("acquiring_thread").and_then(Value::as_i64);
            let wt = payload.get("writer_thread").and_then(Value::as_i64);
            let res = workspace_lease_core::try_acquire_decision(
                acq,
                wt,
                &vec_i64(payload, "readers"),
                &vec_i64(payload, "file_writers"),
                &queued,
                &holders,
                opt_i64(payload, "thread_id", 0),
                req_str(payload, "mode")?,
                opt_f64(payload, "now", 0.0),
                opt_f64(payload, "max_holder_age", 2.0),
            );
            Ok(Value::String(res.to_owned()))
        })()),

        _ => crate::rpc_part2_heavy3::dispatch_heavy3(op, payload),
    }
}

//! Wave 14E JSON-lines RPC dispatcher for deep second-pass retirement ops.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{ProjectError, ProjectResult};
use crate::git_landing_engine;
use crate::git_lanes_engine;
use crate::git_ops_w14e;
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

fn set_strings(payload: &Value, key: &str) -> HashSet<String> {
    vec_strings(payload, key).into_iter().collect()
}

fn map_strings(payload: &Value, key: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

fn btreemap_strings(payload: &Value, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

pub fn dispatch_op_w14e(
    _state: &mut RpcState,
    op: &str,
    payload: &Value,
) -> Option<ProjectResult<Value>> {
    match op {
        // ── lanes.py pure-Rust Git engine ───────────────────────────────
        "w14e_lanes_repository" => Some((|| {
            let path = req_str(payload, "path")?;
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_repository(path, &env)
        })()),
        "w14e_lanes_bound_task_checkout" => Some((|| {
            let cwd = req_str(payload, "cwd")?;
            let venv = opt_str(payload, "virtual_env");
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_bound_task_checkout(cwd, venv, &env)
        })()),
        "w14e_lanes_checkouts" => Some((|| {
            let top = req_str(payload, "top")?;
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_checkouts(top, &env)
        })()),
        "w14e_lanes_is_checkpoint_commit" => Some((|| {
            let cwd = req_str(payload, "cwd")?;
            let rev = req_str(payload, "revision")?;
            let env = map_strings(payload, "env");
            Ok(Value::Bool(git_lanes_engine::lanes_is_checkpoint_commit(
                cwd, rev, &env,
            )?))
        })()),
        "w14e_lanes_replayed_tree" => Some((|| {
            let cwd = req_str(payload, "cwd")?;
            let git_ref = req_str(payload, "ref")?;
            let tree = req_str(payload, "tree")?;
            let env = map_strings(payload, "env");
            Ok(match git_lanes_engine::lanes_replayed_tree(cwd, git_ref, tree, &env) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        })()),
        "w14e_lanes_create" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let base = opt_str(payload, "base");
            let lane_root = req_str(payload, "lane_root")?;
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_create(top, branch, base, lane_root, &env)
        })()),
        "w14e_lanes_restore" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let lane_root = req_str(payload, "lane_root")?;
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_restore(top, branch, lane_root, &env)
        })()),
        "w14e_lanes_capture_working_tree" => Some((|| {
            let checkout = req_str(payload, "checkout")?;
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_capture_working_tree(checkout, &env)
        })()),
        "w14e_lanes_save_wip" => Some((|| {
            let checkout = req_str(payload, "checkout")?;
            let cap_head = opt_str(payload, "captured_head");
            let cap_tree = opt_str(payload, "captured_tree");
            let captured = cap_head.zip(cap_tree);
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_save_wip(checkout, captured, &env)
        })()),
        "w14e_lanes_commit_checkpoint" => Some((|| {
            let checkout = req_str(payload, "checkout")?;
            let cap_head = opt_str(payload, "captured_head");
            let cap_tree = opt_str(payload, "captured_tree");
            let captured = cap_head.zip(cap_tree);
            let message = opt_str(payload, "message").unwrap_or("");
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_commit_checkpoint(checkout, captured, message, &env)
        })()),
        "w14e_lanes_sync_with_trunk" => Some((|| {
            let checkout = req_str(payload, "checkout")?;
            let top = req_str(payload, "top")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_sync_with_trunk(checkout, top, &lane_parents, &env)
        })()),
        "w14e_lanes_retire" => Some((|| {
            let top = req_str(payload, "top")?;
            let checkout = req_str(payload, "checkout")?;
            let tip = req_str(payload, "tip")?;
            let lane_root = req_str(payload, "lane_root")?;
            let has_free_space = opt_bool(payload, "has_free_space", true);
            let blocked_by_binding = opt_bool(payload, "blocked_by_binding", false);
            let env = map_strings(payload, "env");
            Ok(Value::String(git_lanes_engine::lanes_retire(
                top,
                checkout,
                tip,
                lane_root,
                has_free_space,
                blocked_by_binding,
                &env,
            )?))
        })()),
        "w14e_lanes_remove" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let lane_root = req_str(payload, "lane_root")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let has_free_space = opt_bool(payload, "has_free_space", true);
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_remove(
                top,
                branch,
                lane_root,
                &lane_parents,
                has_free_space,
                &env,
            )
        })()),
        "w14e_lanes_branch_integrated" => Some((|| {
            let top = req_str(payload, "top")?;
            let trunk = req_str(payload, "trunk")?;
            let branch = req_str(payload, "branch")?;
            let env = map_strings(payload, "env");
            Ok(Value::Bool(git_lanes_engine::lanes_branch_integrated(
                top, trunk, branch, &env,
            )))
        })()),
        "w14e_lanes_branch_tip" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let env = map_strings(payload, "env");
            Ok(Value::String(git_lanes_engine::branch_tip(
                std::path::Path::new(top),
                branch,
                &env,
            )))
        })()),
        "w14e_lanes_branch_contained" => Some((|| {
            let top = req_str(payload, "top")?;
            let trunk = req_str(payload, "trunk")?;
            let branch = req_str(payload, "branch")?;
            let env = map_strings(payload, "env");
            let (contained, ahead) = git_lanes_engine::branch_contained(
                std::path::Path::new(top),
                trunk,
                branch,
                &env,
            );
            Ok(json!({ "contained": contained, "ahead": ahead }))
        })()),
        "w14e_lanes_cleanup_merged" => Some((|| {
            let top = req_str(payload, "top")?;
            let lane_root = req_str(payload, "lane_root")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let active_roots = set_strings(payload, "active_roots");
            let skip_branches = set_strings(payload, "skip_branches");
            let cwd_real = req_str(payload, "cwd_real")?;
            let dry_run = opt_bool(payload, "dry_run", false);
            let force = opt_bool(payload, "force", false);
            let save_dirty = opt_bool(payload, "save_dirty", true);
            let has_free_space = opt_bool(payload, "has_free_space", true);
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_cleanup_merged(
                top,
                lane_root,
                &lane_parents,
                &active_roots,
                &skip_branches,
                cwd_real,
                dry_run,
                force,
                save_dirty,
                has_free_space,
                &env,
            )
        })()),
        "w14e_lanes_list" => Some((|| {
            let top = req_str(payload, "top")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let queued = map_strings(payload, "queued_states");
            let env = map_strings(payload, "env");
            Ok(Value::Array(git_lanes_engine::lanes_list(
                top,
                &lane_parents,
                &queued,
                &env,
            )?))
        })()),
        "w14e_lanes_prepare_spare_step" => Some((|| {
            let top = req_str(payload, "top")?;
            let root = req_str(payload, "root")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let abandoned = vec_strings(payload, "abandoned_entries");
            let create_name = opt_str(payload, "create_name");
            let env = map_strings(payload, "env");
            git_lanes_engine::lanes_prepare_spare_step(
                top,
                root,
                &lane_parents,
                &abandoned,
                create_name,
                &env,
            )
        })()),

        // ── stale_residue.py pure-Rust Git engine ───────────────────────
        "w14e_sr_superseded" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let path = req_str(payload, "path")?;
            let oid = req_str(payload, "oid")?;
            let env = map_strings(payload, "env");
            Ok(
                match git_lanes_engine::sr_superseded_git(
                    std::path::Path::new(top),
                    head,
                    path,
                    oid,
                    &env,
                )? {
                    Some(v) => v,
                    None => Value::Null,
                },
            )
        })()),
        "w14e_sr_prove" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let candidates = btreemap_strings(payload, "candidates");
            let discarded: Vec<Value> = payload
                .get("discarded")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let env = map_strings(payload, "env");
            Ok(Value::Object(git_lanes_engine::sr_prove_git(
                top, head, &candidates, &discarded, &env,
            )?))
        })()),
        "w14e_sr_discard" => Some((|| {
            let top = req_str(payload, "top")?;
            let paths = vec_strings(payload, "paths");
            let discarded: Vec<Value> = payload
                .get("discarded")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let pid = payload.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let env = map_strings(payload, "env");
            Ok(Value::Array(git_lanes_engine::sr_discard_git(
                top, &paths, &discarded, pid, &env,
            )?))
        })()),

        // ── git_object_maintenance.py pure-Rust Git engine ──────────────
        "w14e_gom_report" => Some((|| {
            let git_bin = opt_str(payload, "git_bin").unwrap_or("git");
            let repo = req_str(payload, "repo")?;
            let expiry = req_str(payload, "expiry")?;
            let env = map_strings(payload, "env");
            Ok(json!(git_lanes_engine::gom_report_git(
                git_bin, repo, expiry, &env
            )?))
        })()),
        "w14e_gom_apply" => Some((|| {
            let git_bin = opt_str(payload, "git_bin").unwrap_or("git");
            let repo = req_str(payload, "repo")?;
            let common = req_str(payload, "common")?;
            let expiry = req_str(payload, "expiry")?;
            let fsck = opt_bool(payload, "fsck", false);
            let env = map_strings(payload, "env");
            git_lanes_engine::gom_apply_git(git_bin, repo, common, expiry, fsck, &env)
        })()),
        "w14e_gom_threshold" => Some((|| {
            let git_bin = opt_str(payload, "git_bin").unwrap_or("git");
            let repo = req_str(payload, "repo")?;
            let name = req_str(payload, "name")?;
            let default_val = payload
                .get("default")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let env = map_strings(payload, "env");
            Ok(json!(git_lanes_engine::gom_threshold_git(
                git_bin,
                repo,
                name,
                default_val,
                &env
            )?))
        })()),

        // ── generated_integration.py pure-Rust registry & matching ──────
        "w14e_gi_catalog" => Some(Ok(git_landing_engine::gi_catalog())),
        "w14e_gi_output_family" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(match git_landing_engine::gi_output_family(path) {
                Some(f) => Value::String(f.to_owned()),
                None => Value::Null,
            })
        })()),
        "w14e_gi_vite_graph_path" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(Value::Bool(git_landing_engine::gi_vite_graph_path(path)))
        })()),
        "w14e_gi_conflict_output_family" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(match git_landing_engine::gi_conflict_output_family(path) {
                Some(f) => Value::String(f.to_owned()),
                None => Value::Null,
            })
        })()),
        "w14e_gi_affected_families" => Some({
            let paths = vec_strings(payload, "paths");
            Ok(json!(git_landing_engine::gi_affected_families(&paths)))
        }),
        "w14e_gi_family_roots" => Some((|| {
            let families = vec_strings(payload, "families");
            Ok(json!(git_landing_engine::gi_family_roots(&families)?))
        })()),
        "w14e_gi_classify_conflicts" => Some({
            let paths = vec_strings(payload, "paths");
            Ok(match git_landing_engine::gi_classify_conflicts(&paths) {
                Some((fams, previews)) => json!({ "families": fams, "previews": previews }),
                None => Value::Null,
            })
        }),
        "w14e_gi_command" => Some((|| {
            let family = req_str(payload, "family")?;
            let check = opt_bool(payload, "check", false);
            let python_exe = req_str(payload, "python_exe")?;
            Ok(json!(git_landing_engine::gi_command(
                family, check, python_exe
            )?))
        })()),
        "w14e_gi_parse_ls_tree_records" => Some((|| {
            let entries_stdout = req_str(payload, "entries_stdout")?;
            let conflicts = vec_strings(payload, "conflicts");
            Ok(Value::String(git_landing_engine::gi_parse_ls_tree_records(
                entries_stdout,
                &conflicts,
            )?))
        })()),

        // ── checkout_landing.py pure-Rust Git engine ────────────────────
        "w14e_cl_tree_files" => Some((|| {
            let top = req_str(payload, "top")?;
            let revision = req_str(payload, "revision")?;
            let roots = vec_strings(payload, "roots");
            let env = map_strings(payload, "env");
            git_landing_engine::cl_tree_files_rust(std::path::Path::new(top), revision, &roots, &env)
        })()),
        "w14e_cl_generated_tree" => Some((|| {
            let top = req_str(payload, "top")?;
            let tree = req_str(payload, "tree")?;
            let outputs_b64 = payload
                .get("outputs_b64")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let old_modes = map_strings(payload, "old_modes");
            let env = map_strings(payload, "env");
            Ok(Value::String(git_landing_engine::cl_generated_tree_rust(
                top,
                tree,
                &outputs_b64,
                &old_modes,
                &env,
            )?))
        })()),
        "w14e_cl_prepare_generated" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let tree = req_str(payload, "tree")?;
            let env = map_strings(payload, "env");
            git_landing_engine::cl_prepare_generated_rust(top, head, tree, &env)
        })()),
        "w14e_cl_plan_steps" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let plan_tree = req_str(payload, "plan_tree")?;
            let file_mode = opt_bool(payload, "file_mode", true);
            let families = vec_strings(payload, "families");
            let observed = payload
                .get("observed")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let precomputed: Option<Vec<Value>> = payload
                .get("changes")
                .and_then(Value::as_array)
                .cloned();
            let env = map_strings(payload, "env");
            git_landing_engine::cl_plan_steps_rust(
                top,
                head,
                plan_tree,
                file_mode,
                &families,
                &observed,
                precomputed.as_deref(),
                &env,
            )
        })()),
        "w14e_cl_smudge_batch" => Some((|| {
            let top = req_str(payload, "top")?;
            let items: Vec<Value> = payload
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let env = map_strings(payload, "env");
            git_landing_engine::cl_smudge_batch_rust(top, &items, &env)
        })()),
        "w14e_cl_finish_generated_finalize" => Some((|| {
            let top = req_str(payload, "top")?;
            let plan_tree = req_str(payload, "plan_tree")?;
            let roots = vec_strings(payload, "roots");
            let output_paths = vec_strings(payload, "output_paths");
            let observed = payload
                .get("observed")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let existing_steps = payload
                .get("existing_steps")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let before_entries = payload
                .get("before_entries")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let outputs_b64 = payload
                .get("outputs_b64")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let current_b64 = payload
                .get("current_b64")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let before_b64 = payload
                .get("before_b64")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let env = map_strings(payload, "env");
            git_landing_engine::cl_finish_generated_finalize_rust(
                top,
                plan_tree,
                &roots,
                &output_paths,
                &observed,
                &existing_steps,
                &before_entries,
                &outputs_b64,
                &current_b64,
                &before_b64,
                &env,
            )
        })()),
        "w14e_cl_revalidate" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch_ref = req_str(payload, "branch_ref")?;
            let head = req_str(payload, "head")?;
            let steps: Vec<Value> = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let observed = payload
                .get("observed")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let roots = vec_strings(payload, "roots");
            let untracked = vec_strings(payload, "untracked");
            let env = map_strings(payload, "env");
            git_landing_engine::cl_revalidate_rust(
                top,
                branch_ref,
                head,
                &steps,
                &observed,
                &roots,
                &untracked,
                &env,
            )
        })()),
        "w14e_cl_prepare_index_and_apply" => Some((|| {
            let index_path = req_str(payload, "index_path")?;
            let top = req_str(payload, "top")?;
            let index_steps: Vec<Value> = payload
                .get("index_steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let apply_steps: Vec<Value> = payload
                .get("apply_steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let oid_length = payload
                .get("oid_length")
                .and_then(Value::as_u64)
                .unwrap_or(40) as usize;
            let pid = payload.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let env = map_strings(payload, "env");
            git_landing_engine::cl_prepare_index_and_apply_rust(
                index_path,
                top,
                &index_steps,
                &apply_steps,
                oid_length,
                pid,
                &env,
            )
        })()),

        // ── branch_landing.py pure-Rust Git engine ──────────────────────
        "w14e_bl_resolve_top_and_label" => Some((|| {
            let into = opt_str(payload, "into");
            let cwd = req_str(payload, "cwd")?;
            let branch = req_str(payload, "branch")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_resolve_top_and_label_rust(into, cwd, branch, &env)
        })()),
        "w14e_bl_land_now_preflight" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_land_now_preflight_rust(top, branch, &env)
        })()),
        "w14e_bl_land_now_validate" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let branch_ref = req_str(payload, "branch_ref")?;
            let source_ref = req_str(payload, "source_ref")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_land_now_validate_rust(top, branch, branch_ref, source_ref, &env)
        })()),
        "w14e_bl_loop_head_state" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch_ref = req_str(payload, "branch_ref")?;
            let source = req_str(payload, "source")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_loop_head_state_rust(top, branch_ref, source, &env)
        })()),
        "w14e_bl_sanity_check_tree" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let tree = req_str(payload, "tree")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_sanity_check_tree_rust(top, head, tree, &env)
        })()),
        "w14e_bl_fast_forward_check" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let head_ref = opt_str(payload, "head_ref").unwrap_or("");
            let env = map_strings(payload, "env");
            git_landing_engine::bl_fast_forward_check_rust(top, head, source, head_ref, &env)
        })()),
        "w14e_bl_merge_tree_in_memory" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_merge_tree_in_memory_rust(top, head, source, &env)
        })()),
        "w14e_bl_merge_recursive_bases" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let env = map_strings(payload, "env");
            git_landing_engine::bl_merge_recursive_bases_rust(top, head, source, &env)
        })()),
        "w14e_bl_merge_in_scratch" => Some((|| {
            let top = req_str(payload, "top")?;
            let scratch = req_str(payload, "scratch")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let bases = vec_strings(payload, "bases");
            let env = map_strings(payload, "env");
            git_landing_engine::bl_merge_in_scratch_rust(top, scratch, head, source, &bases, &env)
        })()),
        "w14e_bl_cleanup" => Some((|| {
            let top = req_str(payload, "top")?;
            let source_ref = req_str(payload, "source_ref")?;
            let tip = req_str(payload, "tip")?;
            let lane_root = req_str(payload, "lane_root")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let has_free_space = opt_bool(payload, "has_free_space", true);
            let env = map_strings(payload, "env");
            git_landing_engine::bl_cleanup_rust(
                top,
                source_ref,
                tip,
                lane_root,
                &lane_parents,
                has_free_space,
                &env,
            )
        })()),
        "w14e_bl_notify_diff" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let commit = req_str(payload, "commit")?;
            let source_ref = opt_str(payload, "source_ref").unwrap_or("");
            let env = map_strings(payload, "env");
            git_landing_engine::bl_notify_diff_rust(top, head, commit, source_ref, &env)
        })()),
        "w14e_bl_commit_tree" => Some((|| {
            let top = req_str(payload, "top")?;
            let tree = req_str(payload, "tree")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let message = req_str(payload, "message")?;
            let env = map_strings(payload, "env");
            Ok(Value::String(git_landing_engine::bl_commit_tree_rust(
                top, tree, head, source, message, &env,
            )?))
        })()),
        "w14e_bl_overlap_advice" => Some(Ok(Value::String(
            git_landing_engine::bl_overlap_advice().to_owned(),
        ))),

        // ── integration_radar.py pure-Rust Git ops ──────────────────────
        "w14e_radar_merge_base" => Some((|| {
            let root = req_str(payload, "root")?;
            let git_dir = req_str(payload, "git_dir")?;
            let common_dir = req_str(payload, "common_dir")?;
            let trunk = req_str(payload, "trunk")?;
            let cached_head = opt_str(payload, "cached_head");
            let cached_trunk = opt_str(payload, "cached_trunk");
            let cached_base = opt_str(payload, "cached_base");
            let env = map_strings(payload, "env");
            git_ops_w14e::radar_merge_base_rust(
                root,
                git_dir,
                common_dir,
                trunk,
                cached_head,
                cached_trunk,
                cached_base,
                &env,
            )
        })()),
        "w14e_radar_live_paths" => Some((|| {
            let root = req_str(payload, "root")?;
            let base = req_str(payload, "base")?;
            let wanted = vec_strings(payload, "wanted");
            let env = map_strings(payload, "env");
            Ok(match git_ops_w14e::radar_live_paths_rust(root, base, &wanted, &env)? {
                Some(v) => json!(v),
                None => Value::Null,
            })
        })()),
        "w14e_radar_landed_advice" => Some((|| {
            let checkout_root = req_str(payload, "checkout_root")?;
            let trunk = req_str(payload, "trunk")?;
            let base = req_str(payload, "base")?;
            let trunk_sha = req_str(payload, "trunk_sha")?;
            let written = vec_strings(payload, "written");
            let seen = set_strings(payload, "seen");
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let env = map_strings(payload, "env");
            git_ops_w14e::radar_landed_advice_rust(
                checkout_root,
                trunk,
                base,
                trunk_sha,
                &written,
                &seen,
                now_ms,
                &env,
            )
        })()),
        "w14e_radar_group_written" => Some((|| {
            let base_dir = req_str(payload, "base_dir")?;
            let paths = vec_strings(payload, "paths");
            let ceiling_env = opt_str(payload, "ceiling_env").unwrap_or("");
            Ok(Value::Array(git_ops_w14e::radar_group_written_rust(
                base_dir,
                &paths,
                ceiling_env,
            )))
        })()),

        // ── merge_queue.py pure-Rust Git & state ops ────────────────────
        "w14e_mq_submit_prepare" => Some((|| {
            let top = req_str(payload, "top")?;
            let common = req_str(payload, "common")?;
            let branch = req_str(payload, "branch")?;
            let source_tip = opt_str(payload, "source_tip").unwrap_or("");
            let checkout = opt_str(payload, "checkout").unwrap_or("");
            let lane_parents = vec_strings(payload, "lane_parents");
            let env = map_strings(payload, "env");
            git_ops_w14e::mq_submit_prepare_rust(
                top,
                common,
                branch,
                source_tip,
                checkout,
                &lane_parents,
                &env,
            )
        })()),
        "w14e_mq_write_submit" => Some((|| {
            let queue_file = req_str(payload, "queue_file")?;
            let branch = req_str(payload, "branch")?;
            let checkout = opt_str(payload, "checkout").unwrap_or("");
            let owner = opt_str(payload, "owner").unwrap_or("");
            let owner_user_id = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let source = req_str(payload, "source")?;
            let trunk = opt_str(payload, "trunk").unwrap_or("");
            let reason = opt_str(payload, "reason").unwrap_or("");
            let fingerprint = req_str(payload, "fingerprint")?;
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            git_ops_w14e::mq_write_submit_rust(
                queue_file,
                branch,
                checkout,
                owner,
                owner_user_id,
                source,
                trunk,
                reason,
                fingerprint,
                now,
            )
        })()),
        "w14e_mq_clear" => Some((|| {
            let queue_file = req_str(payload, "queue_file")?;
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let through = opt_str(payload, "through").unwrap_or("");
            let env = map_strings(payload, "env");
            Ok(Value::Bool(git_ops_w14e::mq_clear_rust(
                queue_file, top, branch, through, &env,
            )?))
        })()),
        "w14e_mq_save" => Some((|| {
            let queue_file = req_str(payload, "queue_file")?;
            let branch = req_str(payload, "branch")?;
            let changes = payload
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            Ok(Value::Bool(git_ops_w14e::mq_save_rust(
                queue_file, branch, &changes, now,
            )?))
        })()),
        "w14e_mq_drain_prepare" => Some((|| {
            let queue_file = req_str(payload, "queue_file")?;
            let top = req_str(payload, "top")?;
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            let env = map_strings(payload, "env");
            git_ops_w14e::mq_drain_prepare_rust(queue_file, top, now, &env)
        })()),
        "w14e_mq_process_precheck" => Some((|| {
            let queue_file = req_str(payload, "queue_file")?;
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
            let env = map_strings(payload, "env");
            git_ops_w14e::mq_process_precheck_rust(queue_file, top, branch, now, &env)
        })()),
        "w14e_mq_repair_command_id" => Some((|| {
            let top = req_str(payload, "top")?;
            let branch = req_str(payload, "branch")?;
            let fingerprint = req_str(payload, "fingerprint")?;
            Ok(Value::String(git_ops_w14e::mq_repair_command_id(
                top,
                branch,
                fingerprint,
            )))
        })()),

        // ── green_spine.py pure-Rust locator + exec ─────────────────────
        "w14e_gs_locate_binary" => Some((|| {
            let override_bin = opt_str(payload, "override").unwrap_or("");
            let code_root = req_str(payload, "code_root")?;
            let repo_path = opt_str(payload, "repo_path");
            let which_bin = opt_str(payload, "which_bin");
            let build_if_missing = opt_bool(payload, "build_if_missing", true);
            Ok(Value::String(git_ops_w14e::gs_locate_binary_rust(
                override_bin,
                code_root,
                repo_path,
                which_bin,
                build_if_missing,
            )?))
        })()),
        "w14e_gs_exec" => Some((|| {
            let binary = req_str(payload, "binary")?;
            let repo_path = req_str(payload, "repo_path")?;
            let args = vec_strings(payload, "args");
            git_ops_w14e::gs_exec_rust(binary, repo_path, &args)
        })()),

        // ── verification.py & landing_verification.py pure-Rust Git ops ─
        "w14e_ver_repo_top" => Some((|| {
            let top = req_str(payload, "top")?;
            let env = map_strings(payload, "env");
            Ok(Value::String(git_ops_w14e::ver_repo_top_rust(top, &env)?))
        })()),
        "w14e_ver_snapshot" => Some((|| {
            let root = req_str(payload, "root")?;
            let env = map_strings(payload, "env");
            git_ops_w14e::ver_snapshot_rust(root, &env)
        })()),
        "w14e_ver_changed_paths" => Some((|| {
            let root = req_str(payload, "root")?;
            let head = req_str(payload, "head")?;
            let tree = req_str(payload, "tree")?;
            let base = opt_str(payload, "base");
            let env = map_strings(payload, "env");
            git_ops_w14e::ver_changed_paths_rust(root, head, tree, base, &env)
        })()),
        "w14e_lv_check_snapshot" => Some((|| {
            let root = req_str(payload, "root")?;
            let tree = req_str(payload, "tree")?;
            let env = map_strings(payload, "env");
            Ok(Value::Bool(git_ops_w14e::lv_check_snapshot_rust(
                root, tree, &env,
            )?))
        })()),
        "w14e_lv_invalidate_bytecode" => Some((|| {
            let root = req_str(payload, "root")?;
            let revision = req_str(payload, "revision")?;
            let previous = opt_str(payload, "previous");
            let env = map_strings(payload, "env");
            git_ops_w14e::lv_invalidate_bytecode_git_rust(root, revision, previous, &env)?;
            Ok(Value::Bool(true))
        })()),
        "w14e_lv_verify_merge_prep" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let source = req_str(payload, "source")?;
            let merged_root = req_str(payload, "merged_root")?;
            let tree = opt_str(payload, "tree");
            let env = map_strings(payload, "env");
            git_ops_w14e::lv_verify_merge_prep_rust(top, head, source, merged_root, tree, &env)
        })()),
        "w14e_lv_present_files" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let files = vec_strings(payload, "files");
            let env = map_strings(payload, "env");
            Ok(json!(git_ops_w14e::lv_present_files_rust(
                top, head, &files, &env
            )?))
        })()),
        "w14e_lv_check_revision_prep" => Some((|| {
            let top = req_str(payload, "top")?;
            let base = req_str(payload, "base")?;
            let expected = opt_str(payload, "expected_revision");
            let env = map_strings(payload, "env");
            git_ops_w14e::lv_check_revision_prep_rust(top, base, expected, &env)
        })()),
        "w14e_lv_warm_check_reusable" => Some((|| {
            let top = req_str(payload, "top")?;
            let warm = req_str(payload, "warm")?;
            let head = req_str(payload, "head")?;
            let env = map_strings(payload, "env");
            Ok(Value::Bool(git_ops_w14e::lv_warm_check_reusable_rust(
                top, warm, head, &env,
            )?))
        })()),
        "w14e_lv_worktree_manage" => Some((|| {
            let top = req_str(payload, "top")?;
            let target = req_str(payload, "target")?;
            let revision = opt_str(payload, "revision").unwrap_or("");
            let action = req_str(payload, "action")?;
            let env = map_strings(payload, "env");
            git_ops_w14e::lv_worktree_manage_rust(top, target, revision, action, &env)?;
            Ok(Value::Bool(true))
        })()),
        "w14e_lv_record_batch_prep" => Some((|| {
            let top = req_str(payload, "top")?;
            let head = req_str(payload, "head")?;
            let env = map_strings(payload, "env");
            git_ops_w14e::lv_record_batch_prep_rust(top, head, &env)
        })()),
        "w14e_lv_native_candidates" => Some((|| {
            let root = req_str(payload, "root")?;
            let code_root = req_str(payload, "code_root")?;
            let env_test_bin = opt_str(payload, "env_test_bin").unwrap_or("");
            let env_bin = opt_str(payload, "env_bin").unwrap_or("");
            let which_bin = opt_str(payload, "which_bin").unwrap_or("");
            let is_nt = opt_bool(payload, "is_nt", false);
            let env = map_strings(payload, "env");
            Ok(json!(git_ops_w14e::lv_native_candidates_rust(
                root,
                code_root,
                env_test_bin,
                env_bin,
                which_bin,
                is_nt,
                &env
            )?))
        })()),

        // ── task_spares.py & lane_cli.py helpers ────────────────────────
        "w14e_ts_prepare_scan" => Some((|| {
            let directory = req_str(payload, "directory")?;
            let preparing_prefix = req_str(payload, "preparing_prefix")?;
            let spare_prefix = req_str(payload, "spare_prefix")?;
            let head = req_str(payload, "head")?;
            Ok(git_ops_w14e::ts_prepare_scan_rust(
                directory,
                preparing_prefix,
                spare_prefix,
                head,
            ))
        })()),
        "w14e_ts_recycle_precheck" => Some((|| {
            let directory = req_str(payload, "directory")?;
            let checkout = req_str(payload, "checkout")?;
            let markers = vec_strings(payload, "markers");
            Ok(Value::Bool(git_ops_w14e::ts_recycle_precheck_rust(
                directory, checkout, &markers,
            )))
        })()),
        "w14e_lane_cli_resolve_use" => Some((|| {
            let top = req_str(payload, "top")?;
            let target = req_str(payload, "target")?;
            let lane_parents = vec_strings(payload, "lane_parents");
            let checkouts: Vec<Value> = payload
                .get("checkouts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            git_ops_w14e::lane_cli_resolve_use_rust(top, target, &lane_parents, &checkouts)
        })()),

        _ => None,
    }
}

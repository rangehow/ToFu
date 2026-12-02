//! Wave 4B heavy subsystem RPC router (`copy_exec`, `tree_index_core`,
//! `content_shadow_core`, `managed_repo_core`, `impact_core`, and upcoming
//! Wave 4B-2/4B-3 modules).

use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::content_shadow_core;
use crate::copy_exec;
use crate::error::ProjectResult;
use crate::impact_core;
use crate::managed_repo_core;
use crate::rpc_part2::{opt_bool, opt_i64, opt_str, req_str, vec_strings};
use crate::tree_index_core;

fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_i64(payload: &Value, key: &str) -> Vec<i64> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn set_strings(payload: &Value, key: &str) -> HashSet<String> {
    vec_strings(payload, key).into_iter().collect()
}

fn map_string_string(payload: &Value, key: &str) -> HashMap<String, String> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn map_string_set(payload: &Value, key: &str) -> HashMap<String, HashSet<String>> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let s = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn map_string_vec(payload: &Value, key: &str) -> HashMap<String, Vec<String>> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let s = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn map_known_fps(payload: &Value, key: &str) -> HashMap<String, Option<HashMap<String, String>>> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let val = v.as_object().map(|m| {
                        m.iter()
                            .filter_map(|(uk, uv)| Some((uk.clone(), uv.as_str()?.to_owned())))
                            .collect()
                    });
                    (k.clone(), val)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_op_part2_heavy(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── copy_exec ───────────────────────────────────────────────────────
        "copy_exec_walk_sources" => Some((|| {
            let sources = payload
                .get("sources")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| {
                            Some(copy_exec::SourceSpec {
                                display: s.get("display")?.as_str()?.to_owned(),
                                follow_root: s
                                    .get("follow_root")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let input = copy_exec::WalkPlanInput {
                sources,
                dest: req_str(payload, "dest")?.to_owned(),
                cwd: req_str(payload, "cwd")?.to_owned(),
                recursive: opt_bool(payload, "recursive", false),
                one_file_system: opt_bool(payload, "one_file_system", false),
                utf8_locale: opt_bool(payload, "utf8_locale", true),
            };
            Ok(copy_exec::walk_sources(&input))
        })()),
        "copy_exec_make_dir" => Some((|| {
            Ok(copy_exec::make_dir(
                req_str(payload, "src_disp")?,
                req_str(payload, "dst_abs")?,
                req_str(payload, "dst_disp")?,
                opt_bool(payload, "verbose", false),
                opt_bool(payload, "utf8_locale", true),
            ))
        })()),
        "copy_exec_file" => Some((|| {
            Ok(copy_exec::copy_one_file(
                req_str(payload, "src_abs")?,
                req_str(payload, "src_disp")?,
                req_str(payload, "dst_abs")?,
                req_str(payload, "dst_disp")?,
                opt_i64(payload, "mode", 0o644) as u32,
                opt_i64(payload, "size", 0).max(0) as u64,
                opt_i64(payload, "blocks", 0).max(0) as u64,
                opt_i64(payload, "atime_ns", 0),
                opt_i64(payload, "mtime_ns", 0),
                opt_bool(payload, "no_clobber", false),
                opt_bool(payload, "update", false),
                opt_bool(payload, "force", false),
                opt_bool(payload, "preserve", false),
                opt_bool(payload, "verbose", false),
                opt_bool(payload, "utf8_locale", true),
            ))
        })()),
        "copy_exec_symlink" => Some((|| {
            Ok(copy_exec::copy_one_symlink(
                req_str(payload, "src_abs")?,
                req_str(payload, "src_disp")?,
                req_str(payload, "dst_abs")?,
                req_str(payload, "dst_disp")?,
                opt_i64(payload, "mtime_ns", 0),
                opt_bool(payload, "no_clobber", false),
                opt_bool(payload, "update", false),
                opt_bool(payload, "verbose", false),
                opt_bool(payload, "utf8_locale", true),
            ))
        })()),
        "copy_exec_hardlink" => Some((|| {
            Ok(copy_exec::make_hardlink(
                req_str(payload, "canonical_abs")?,
                req_str(payload, "dst_abs")?,
                req_str(payload, "dst_disp")?,
                opt_bool(payload, "utf8_locale", true),
            ))
        })()),
        "copy_exec_dir_meta" => Some((|| {
            Ok(copy_exec::apply_dir_metadata(
                req_str(payload, "dst_abs")?,
                opt_i64(payload, "mode", 0o755) as u32,
                opt_i64(payload, "atime_ns", 0),
                opt_i64(payload, "mtime_ns", 0),
            ))
        })()),

        // ── tree_index_core ─────────────────────────────────────────────────
        "tidx_blob_size" => Some((|| {
            let root = req_str(payload, "root")?;
            let paths = vec_strings(payload, "paths");
            let partial_dirs = vec_strings(payload, "partial_dirs");
            Ok(json!(tree_index_core::tfix_blob_size(
                root,
                &paths,
                &partial_dirs
            )))
        })()),
        "tidx_encode_blob" => Some((|| {
            let root = req_str(payload, "root")?;
            let built_at = opt_f64(payload, "built_at", 0.0);
            let paths = vec_strings(payload, "paths");
            let sizes = vec_i64(payload, "sizes");
            let mtimes = vec_i64(payload, "mtimes");
            let partial_dirs = vec_strings(payload, "partial_dirs");
            let bytes = tree_index_core::encode_blob(
                root,
                built_at,
                &paths,
                &sizes,
                &mtimes,
                &partial_dirs,
            )?;
            Ok(Value::String(
                base64::engine::general_purpose::STANDARD.encode(bytes),
            ))
        })()),
        "tidx_persist_write" => Some((|| {
            let root = req_str(payload, "root")?;
            let built_at = opt_f64(payload, "built_at", 0.0);
            let paths = vec_strings(payload, "paths");
            let sizes = vec_i64(payload, "sizes");
            let mtimes = vec_i64(payload, "mtimes");
            let partial_dirs = vec_strings(payload, "partial_dirs");
            let tmp_path = req_str(payload, "tmp_path")?;
            let len = tree_index_core::persist_write(
                root,
                built_at,
                &paths,
                &sizes,
                &mtimes,
                &partial_dirs,
                tmp_path,
            )?;
            Ok(json!(len))
        })()),
        "tidx_load_disk" => Some((|| {
            let path = req_str(payload, "path")?;
            let expected_root = req_str(payload, "expected_root")?;
            Ok(tree_index_core::load_disk(path, expected_root).unwrap_or(Value::Null))
        })()),
        "tidx_prefix_bounds" => Some((|| {
            let paths = vec_strings(payload, "paths");
            let rel_prefix = opt_str(payload, "rel_prefix").unwrap_or("");
            let (lo, hi) = tree_index_core::prefix_bounds(&paths, rel_prefix);
            Ok(json!([lo, hi]))
        })()),
        "tidx_covers" => Some((|| {
            let paths = vec_strings(payload, "paths");
            let partial_dirs = vec_strings(payload, "partial_dirs");
            let rel_prefix = opt_str(payload, "rel_prefix").unwrap_or("");
            Ok(Value::Bool(tree_index_core::covers(
                &paths,
                &partial_dirs,
                rel_prefix,
            )))
        })()),
        "tidx_find_matching" => Some((|| {
            let paths = vec_strings(payload, "paths");
            let sizes = vec_i64(payload, "sizes");
            let rel_prefix = opt_str(payload, "rel_prefix").unwrap_or("");
            let pattern = req_str(payload, "pattern")?;
            let cap = opt_i64(payload, "cap", 100).max(0) as usize;
            let cs = opt_bool(payload, "case_sensitive", false);
            let rows =
                tree_index_core::find_matching(&paths, &sizes, rel_prefix, pattern, cap, cs)?;
            Ok(Value::Array(
                rows.into_iter().map(|(p, s)| json!([p, s])).collect(),
            ))
        })()),
        "tidx_grep_candidates" => Some((|| {
            let root = req_str(payload, "root")?;
            let paths = vec_strings(payload, "paths");
            let sizes = vec_i64(payload, "sizes");
            let rel_prefix = opt_str(payload, "rel_prefix").unwrap_or("");
            let include = opt_str(payload, "include");
            let (out, total) =
                tree_index_core::grep_candidates(root, &paths, &sizes, rel_prefix, include)?;
            Ok(json!({"paths": out, "total": total}))
        })()),
        "tidx_freshness_evidence" => Some((|| {
            let age_s = opt_f64(payload, "age_s", 0.0);
            let base_s = opt_f64(payload, "base_s", 45.0);
            let sched_s = opt_f64(payload, "scheduled_refresh_s", 45.0);
            Ok(tree_index_core::freshness_evidence(age_s, base_s, sched_s).unwrap_or(Value::Null))
        })()),
        "tidx_refresh_schedule" => Some((|| {
            Ok(tree_index_core::refresh_schedule(
                opt_bool(payload, "unchanged", false),
                opt_i64(payload, "prev_unchanged_refreshes", 0),
                opt_f64(payload, "prev_refresh_after_s", 45.0),
                opt_f64(payload, "stale_after_s", 45.0),
                opt_f64(payload, "stable_refresh_max_s", 180.0),
            ))
        })()),
        "tidx_storage_scan_dir" => Some((|| {
            let parent_dir = req_str(payload, "parent_dir")?;
            let target_name = req_str(payload, "target_name")?;
            let owner_uid = payload
                .get("owner_uid")
                .and_then(Value::as_u64)
                .map(|u| u as u32);
            let now_s = opt_f64(payload, "now_s", 0.0);
            let orphan_age_s = opt_f64(payload, "orphan_age_s", 86400.0);
            Ok(tree_index_core::storage_scan_dir(
                parent_dir,
                target_name,
                owner_uid,
                now_s,
                orphan_age_s,
            ))
        })()),

        // ── content_shadow_core ─────────────────────────────────────────────
        "cs_identity" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(json!(content_shadow_core::identity(path)?))
        })()),
        "cs_read_manifest" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let fmt = req_str(payload, "format")?;
            Ok(content_shadow_core::read_manifest(dir, fmt))
        })()),
        "cs_owned" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let fmt = req_str(payload, "format")?;
            let root = opt_str(payload, "root");
            Ok(Value::Bool(content_shadow_core::owned(dir, fmt, root)))
        })()),
        "cs_claim_root" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let fmt = req_str(payload, "format")?;
            let root = req_str(payload, "root")?;
            Ok(Value::Bool(content_shadow_core::claim_root(
                dir, fmt, root,
            )?))
        })()),
        "cs_publish_manifest" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let manifest = payload.get("manifest").unwrap_or(&Value::Null);
            content_shadow_core::publish_manifest(dir, manifest)?;
            Ok(Value::Bool(true))
        })()),
        "cs_valid_cached" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let rel = req_str(payload, "relative")?;
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(Value::Bool(content_shadow_core::valid_cached(
                dir, rel, state,
            )))
        })()),
        "cs_check_candidates" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(json!(content_shadow_core::check_candidates(dir, &items)))
        })()),
        "cs_select_candidates" => Some((|| {
            let root = req_str(payload, "root")?;
            let candidates = vec_strings(payload, "candidates");
            let empty_map = serde_json::Map::new();
            let entries = payload
                .get("entries")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let ep = payload.get("entry_paths").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(vec_strings(payload, "entry_paths"))
                }
            });
            let es = payload.get("entry_sizes").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(vec_i64(payload, "entry_sizes"))
                }
            });
            Ok(content_shadow_core::select_candidates(
                root,
                &candidates,
                entries,
                ep.as_deref(),
                es.as_deref(),
                opt_i64(payload, "min_file_bytes", 0),
                opt_i64(payload, "max_file_bytes", i64::MAX),
                opt_i64(payload, "sync_round_files", 2000).max(0) as usize,
            ))
        })()),
        "cs_copy_file" => Some((|| {
            let path = req_str(payload, "path")?;
            let dir = req_str(payload, "directory")?;
            let rel = req_str(payload, "relative")?;
            let ident = vec_i64(payload, "identity");
            let now_s = opt_f64(payload, "now_s", 0.0);
            Ok(
                content_shadow_core::copy_file(path, dir, rel, &ident, now_s)?
                    .unwrap_or(Value::Null),
            )
        })()),
        "cs_reclaim_orphans" => Some((|| {
            let dir = req_str(payload, "directory")?;
            let rels = vec_strings(payload, "entry_relatives");
            Ok(json!(content_shadow_core::reclaim_orphans(dir, &rels)?))
        })()),
        "cs_prune_scan" => Some((|| {
            let home = req_str(payload, "home")?;
            let fmt = req_str(payload, "format")?;
            Ok(content_shadow_core::prune_scan(home, fmt))
        })()),

        // ── managed_repo_core ───────────────────────────────────────────────
        "mr_ancestors" => Some((|| {
            Ok(json!(managed_repo_core::ancestors(req_str(
                payload, "path"
            )?)))
        })()),
        "mr_outermost" => Some((|| {
            Ok(json!(managed_repo_core::outermost(&vec_strings(
                payload, "paths"
            ))))
        })()),
        "mr_anchored_pattern" => Some((|| {
            Ok(
                managed_repo_core::anchored_pattern(req_str(payload, "path")?)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        })()),
        "mr_runtime_patterns" => Some((|| {
            Ok(json!(managed_repo_core::runtime_patterns(
                req_str(payload, "artifact_prefix")?,
                req_str(payload, "gitignore_pattern")?,
                &vec_strings(payload, "forbidden_parts"),
                &vec_strings(payload, "forbidden_roots"),
            )))
        })()),
        "mr_runtime_path" => Some((|| {
            Ok(Value::Bool(managed_repo_core::runtime_path(
                req_str(payload, "path")?,
                req_str(payload, "artifact_prefix")?,
                &set_strings(payload, "forbidden_parts"),
                &set_strings(payload, "forbidden_roots"),
            )))
        })()),
        "mr_source_file" => Some((|| {
            Ok(Value::Bool(managed_repo_core::source_file(req_str(
                payload, "path",
            )?)))
        })()),
        "mr_safe_relative" => Some((|| {
            Ok(Value::Bool(managed_repo_core::safe_relative(
                payload.get("path").unwrap_or(&Value::Null),
            )))
        })()),
        "mr_plan_content" => Some((|| {
            Ok(managed_repo_core::plan_content(
                req_str(payload, "root")?,
                &vec_strings(payload, "untracked"),
                &vec_strings(payload, "tracked"),
                opt_i64(payload, "large_file_bytes", 10 * 1024 * 1024).max(0) as u64,
                opt_i64(payload, "bulk_directory_files", 2000).max(0) as usize,
                opt_str(payload, "nested_projects"),
                &set_strings(payload, "project_manifests"),
            ))
        })()),
        "mr_write_exclude" => Some((|| {
            managed_repo_core::write_exclude(
                req_str(payload, "git_dir")?,
                &vec_strings(payload, "shared"),
                &vec_strings(payload, "skipped"),
                req_str(payload, "artifact_prefix")?,
                req_str(payload, "gitignore_pattern")?,
                &vec_strings(payload, "forbidden_parts"),
                &vec_strings(payload, "forbidden_roots"),
            )?;
            Ok(Value::Bool(true))
        })()),
        "mr_validate_manifest" => Some((|| {
            Ok(Value::Bool(managed_repo_core::validate_manifest(
                payload.get("data").unwrap_or(&Value::Null),
            )))
        })()),
        "mr_holds_managed_path" => Some((|| {
            Ok(Value::Bool(managed_repo_core::holds_managed_path(
                req_str(payload, "root")?,
                req_str(payload, "directory")?,
                &set_strings(payload, "known"),
                req_str(payload, "artifact_prefix")?,
                &set_strings(payload, "forbidden_parts"),
                &set_strings(payload, "forbidden_roots"),
            )))
        })()),
        "mr_hidden_candidates" => Some((|| {
            Ok(json!(managed_repo_core::hidden_candidates(
                &vec_strings(payload, "entries"),
                &set_strings(payload, "known"),
                req_str(payload, "artifact_prefix")?,
                &set_strings(payload, "forbidden_parts"),
                &set_strings(payload, "forbidden_roots"),
            )))
        })()),
        "mr_hidden_finalize" => Some((|| {
            Ok(Value::Object(managed_repo_core::hidden_finalize(
                req_str(payload, "root")?,
                &vec_strings(payload, "candidates"),
                &set_strings(payload, "matched"),
                &set_strings(payload, "known"),
                req_str(payload, "artifact_prefix")?,
                &set_strings(payload, "forbidden_parts"),
                &set_strings(payload, "forbidden_roots"),
            )))
        })()),
        "mr_ambiguous_payload" => Some((|| {
            Ok(managed_repo_core::ambiguous_payload(
                req_str(payload, "root")?,
                &vec_strings(payload, "projects"),
            ))
        })()),
        "mr_shared_folders" => Some((|| {
            managed_repo_core::validate_shared_folders(
                req_str(payload, "root")?,
                &vec_strings(payload, "folders"),
            )
        })()),
        "mr_link_shared_paths" => Some((|| {
            Ok(managed_repo_core::link_shared_paths(
                req_str(payload, "canonical_root")?,
                req_str(payload, "workspace")?,
                &vec_strings(payload, "shared"),
                &vec_strings(payload, "forbidden_roots"),
            ))
        })()),
        "mr_excludes_file_text" => Some((|| {
            Ok(managed_repo_core::excludes_file_text(
                &vec_strings(payload, "paths"),
                &vec_strings(payload, "patterns"),
            )
            .map(Value::String)
            .unwrap_or(Value::Null))
        })()),
        "mr_checkpoint_credential_patterns" => Some((|| {
            Ok(json!(managed_repo_core::checkpoint_credential_patterns(
                &vec_strings(payload, "head_paths"),
                &vec_strings(payload, "base_patterns"),
                req_str(payload, "artifact_prefix")?,
            )))
        })()),

        // ── impact_core ─────────────────────────────────────────────────────
        "imp_records_from_observations" => Some((|| {
            let observations = payload
                .get("observations")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let tests = vec_strings(payload, "tests");
            let blobs = map_string_string(payload, "blobs");
            let tree_id = req_str(payload, "tree_id")?;
            let refs = map_string_set(payload, "refs");
            let global_inputs = map_string_string(payload, "global_inputs");
            let conftest_units_map = map_string_vec(payload, "conftest_units");
            Ok(Value::Array(impact_core::records_from_observations(
                &observations,
                &tests,
                &blobs,
                tree_id,
                &refs,
                &global_inputs,
                &conftest_units_map,
            )))
        })()),
        "imp_affected_check" => Some((|| {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let tree_blobs = map_string_string(payload, "tree_blobs");
            let tree_listings = map_string_string(payload, "tree_listings");
            let known_fps = map_known_fps(payload, "known_fps");
            Ok(impact_core::affected_check(
                record,
                &tree_blobs,
                &tree_listings,
                &known_fps,
            ))
        })()),
        "imp_plan_step" => Some((|| {
            let records: HashMap<String, Value> = payload
                .get("records")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let tests = vec_strings(payload, "tests");
            let static_map = map_string_string(payload, "static");
            let tip_blobs = map_string_string(payload, "tip_blobs");
            let merged_blobs = map_string_string(payload, "merged_blobs");
            let tip_listings = map_string_string(payload, "tip_listings");
            let merged_listings = map_string_string(payload, "merged_listings");
            let known_fps = map_known_fps(payload, "known_fps");
            Ok(impact_core::plan_step(
                &records,
                &tests,
                &static_map,
                &tip_blobs,
                &merged_blobs,
                &tip_listings,
                &merged_listings,
                &known_fps,
            ))
        })()),

        _ => crate::rpc_part2_heavy2::dispatch_op_part2_heavy2(op, payload),
    }
}

//! Extended Part 2 `lib/project_mod/` RPC router (write_paths, scanner/config,
//! radar/queue/lane_cli, checkout_landing/lanes/impact/content_shadow/modifications).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::error::{ProjectError, ProjectResult};
use crate::landing_core;
use crate::radar_queue_core;
use crate::scanner_config_core;
use crate::write_paths_core;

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

fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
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

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_op_part2_ext(op: &str, payload: &Value) -> Option<ProjectResult<Value>> {
    match op {
        // ── write_paths_core ─────────────────────────────────────────────
        "wp_is_temp_path" => Some((|| {
            let p = opt_str(payload, "abs_path").unwrap_or("");
            let roots = vec_strings(payload, "temp_roots");
            Ok(Value::Bool(write_paths_core::is_temp_path(p, &roots)))
        })()),
        "wp_is_forbidden_create" => Some((|| {
            let p = opt_str(payload, "abs_path").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(Value::Bool(write_paths_core::is_forbidden_create_path(
                p, home,
            )))
        })()),
        "wp_git_common_dir" => Some((|| {
            let p = req_str(payload, "checkout_path")?;
            Ok(write_paths_core::git_common_dir(p)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "wp_same_repo_checkout_root" => Some((|| {
            let anchor = opt_str(payload, "anchor");
            let roots = vec_strings(payload, "roots_snapshot");
            Ok(write_paths_core::same_repo_checkout_root(anchor, &roots)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "wp_nearest_existing_dir" => Some((|| {
            let p = req_str(payload, "abs_path")?;
            Ok(write_paths_core::nearest_existing_dir(p)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "wp_classify_abs_write" => Some((|| {
            let p = req_str(payload, "abs_path")?;
            let roots = vec_strings(payload, "roots_snapshot");
            let temps = vec_strings(payload, "temp_roots");
            let home = opt_str(payload, "home");
            Ok(write_paths_core::classify_abs_write(
                p, &roots, &temps, home,
            ))
        })()),
        "wp_mod_attribution" => Some((|| {
            let abs_target = req_str(payload, "abs_target")?;
            let base = req_str(payload, "base")?;
            let rel_path = req_str(payload, "rel_path")?;
            let roots = vec_strings(payload, "roots_snapshot");
            let (mb, mr) = write_paths_core::mod_attribution(abs_target, base, rel_path, &roots);
            Ok(json!([mb, mr]))
        })()),
        "wp_should_record_mod" => Some((|| {
            let abs_target = req_str(payload, "abs_target")?;
            let roots = vec_strings(payload, "roots_snapshot");
            let temps = vec_strings(payload, "temp_roots");
            Ok(Value::Bool(write_paths_core::should_record_modification(
                abs_target, &roots, &temps,
            )))
        })()),

        // ── scanner_config_core ──────────────────────────────────────────
        "scan_find_git_root" => Some((|| {
            let p = req_str(payload, "abs_path")?;
            Ok(scanner_config_core::find_git_root(p)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "scan_should_ignore" => Some((|| {
            let f = req_str(payload, "filename")?;
            let ig: HashSet<String> = vec_strings(payload, "ignore_files").into_iter().collect();
            let bin: HashSet<String> = vec_strings(payload, "binary_exts").into_iter().collect();
            Ok(Value::Bool(scanner_config_core::should_ignore(
                f, &ig, &bin,
            )))
        })()),
        "scan_is_data_file" => Some((|| {
            let f = req_str(payload, "filename")?;
            let size = opt_i64(payload, "size", 0);
            let exts: HashSet<String> = vec_strings(payload, "data_exts").into_iter().collect();
            Ok(Value::Bool(scanner_config_core::is_data_file(
                f, size, &exts,
            )))
        })()),
        "scan_is_likely_data_content" => Some((|| {
            let text = req_str(payload, "text")?;
            let thr = opt_f64(payload, "threshold", 0.6);
            Ok(Value::Bool(scanner_config_core::is_likely_data_content(
                text, thr,
            )))
        })()),
        "scan_fmt_size" => Some((|| {
            let n = opt_i64(payload, "n", 0);
            Ok(Value::String(scanner_config_core::fmt_size(n)))
        })()),
        "scan_estimate_lines" => Some((|| {
            let size = opt_i64(payload, "size", 0);
            let ext = opt_str(payload, "ext").unwrap_or("");
            Ok(json!(scanner_config_core::estimate_lines(size, ext)))
        })()),
        "scan_safe_path_resolve" => Some((|| {
            let base = opt_str(payload, "base").unwrap_or("");
            let rel = opt_str(payload, "rel").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(Value::String(scanner_config_core::safe_path_resolve(
                base, rel, home,
            )?))
        })()),
        "cfg_build_root_policy" => Some((|| {
            let primary = req_str(payload, "primary")?;
            let extras = vec_strings(payload, "extras");
            let readonly = vec_strings(payload, "readonly_paths");
            let cwd = opt_str(payload, "cwd").unwrap_or("/");
            let home = opt_str(payload, "home");
            Ok(scanner_config_core::build_root_policy_entries(
                primary, &extras, &readonly, cwd, home,
            ))
        })()),
        "cfg_readonly_in_roots" => Some((|| {
            let target = req_str(payload, "abs_target")?;
            let roots: Vec<(String, String)> = payload
                .get("roots")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|row| {
                            let a = row.as_array()?;
                            Some((
                                a.first()?.as_str()?.to_owned(),
                                a.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Bool(scanner_config_core::readonly_in_roots(
                target, &roots,
            )))
        })()),
        "cfg_resolve_namespaced" => Some((|| {
            let rel = req_str(payload, "rel_path")?;
            let roots_map = payload
                .get("roots_map")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let primary = opt_str(payload, "primary");
            let scoped = opt_bool(payload, "scoped_view", false);
            let no_reg = opt_bool(payload, "conv_id_without_registry", false);
            let (b, r) = scanner_config_core::resolve_namespaced_in_map(
                rel, &roots_map, primary, scoped, no_reg,
            )?;
            Ok(json!([b, r]))
        })()),

        // ── radar_queue_core ─────────────────────────────────────────────
        "radar_safe" => Some((|| {
            let text = req_str(payload, "text")?;
            Ok(Value::String(radar_queue_core::radar_safe(text)))
        })()),
        "radar_checkout_key" => Some((|| {
            let root = req_str(payload, "root")?;
            Ok(Value::String(radar_queue_core::radar_checkout_key(root)))
        })()),
        "radar_trunk_ref" => Some((|| {
            let cdir = req_str(payload, "common_dir")?;
            Ok(Value::String(radar_queue_core::radar_trunk_ref(cdir)))
        })()),
        "radar_resolve_ref" => Some((|| {
            let cdir = req_str(payload, "common_dir")?;
            let r = req_str(payload, "ref")?;
            Ok(Value::String(radar_queue_core::radar_resolve_ref(cdir, r)))
        })()),
        "radar_head_of" => Some((|| {
            let gd = req_str(payload, "git_dir")?;
            let cd = req_str(payload, "common_dir")?;
            Ok(Value::String(radar_queue_core::radar_head_of(gd, cd)))
        })()),
        "radar_branch_of" => Some((|| {
            let gd = req_str(payload, "git_dir")?;
            Ok(Value::String(radar_queue_core::radar_branch_of(gd)))
        })()),
        "radar_parse_record" => Some((|| {
            let f = req_str(payload, "file")?;
            Ok(radar_queue_core::radar_parse_record(f).unwrap_or(Value::Null))
        })()),
        "radar_read_all_records" => Some((|| {
            let cd = req_str(payload, "common_dir")?;
            Ok(Value::Array(radar_queue_core::radar_read_all_records(cd)))
        })()),
        "radar_mark_paths" => Some((|| {
            let cd = req_str(payload, "common_dir")?;
            let rn = req_str(payload, "record_name")?;
            let paths = vec_strings(payload, "paths");
            radar_queue_core::radar_mark_paths(cd, rn, &paths);
            Ok(Value::Bool(true))
        })()),
        "radar_records_naming" => Some((|| {
            let cd = req_str(payload, "common_dir")?;
            let paths = vec_strings(payload, "paths");
            Ok(Value::Array(radar_queue_core::radar_records_naming(
                cd, &paths,
            )))
        })()),
        "radar_retire" => Some((|| {
            let f = req_str(payload, "file")?;
            let cd = req_str(payload, "common_dir")?;
            let paths = vec_strings(payload, "paths");
            radar_queue_core::radar_retire(f, cd, &paths);
            Ok(Value::Bool(true))
        })()),
        "radar_append_notice" => Some((|| {
            let cd = req_str(payload, "common_dir")?;
            let writer = req_str(payload, "writer")?;
            let text = req_str(payload, "text")?;
            let now_ms = opt_i64(payload, "now_ms", 0);
            radar_queue_core::radar_append_notice(cd, writer, text, now_ms);
            Ok(Value::Bool(true))
        })()),
        "radar_take_notices" => Some((|| {
            let cdirs = vec_strings(payload, "common_dirs");
            let writer = req_str(payload, "writer")?;
            Ok(json!(radar_queue_core::radar_take_notices(&cdirs, writer)))
        })()),
        "radar_format_age" => Some((|| {
            let now_ms = opt_i64(payload, "now_ms", 0);
            let then_ms = opt_i64(payload, "then_ms", 0);
            Ok(Value::String(radar_queue_core::radar_format_age(
                now_ms, then_ms,
            )))
        })()),
        "radar_where_root" => Some((|| {
            let root = req_str(payload, "root")?;
            let main_root = req_str(payload, "main_root")?;
            Ok(Value::String(radar_queue_core::radar_where_root(
                root, main_root,
            )))
        })()),
        "radar_format_overlap" => Some((|| {
            Ok(radar_queue_core::radar_format_overlap(
                req_str(payload, "record_writer")?,
                opt_str(payload, "record_title").unwrap_or(""),
                req_str(payload, "record_checkout")?,
                req_str(payload, "other_root")?,
                opt_str(payload, "other_branch").unwrap_or(""),
                req_str(payload, "my_writer")?,
                opt_str(payload, "my_title").unwrap_or(""),
                req_str(payload, "my_checkout")?,
                opt_str(payload, "my_branch").unwrap_or(""),
                req_str(payload, "main_root")?,
                req_str(payload, "trunk")?,
                &vec_strings(payload, "live"),
                opt_i64(payload, "now_ms", 0),
                opt_i64(payload, "newest_ms", 0),
            ))
        })()),
        "radar_format_landed" => Some((|| {
            Ok(radar_queue_core::radar_format_landed_advice(
                req_str(payload, "checkout_root")?,
                req_str(payload, "relative")?,
                req_str(payload, "trunk")?,
                req_str(payload, "base")?,
                req_str(payload, "trunk_sha")?,
                opt_str(payload, "log_stdout").unwrap_or(""),
                opt_i64(payload, "now_ms", 0),
            )
            .unwrap_or(Value::Null))
        })()),
        "mq_fingerprint" => Some((|| {
            let trunk = opt_str(payload, "trunk").unwrap_or("");
            let source = opt_str(payload, "source").unwrap_or("");
            let checkout = opt_str(payload, "checkout").unwrap_or("");
            Ok(Value::String(radar_queue_core::mq_fingerprint(
                trunk, source, checkout,
            )))
        })()),
        "mq_paths_fingerprint" => Some((|| {
            let root = req_str(payload, "root")?;
            let paths = vec_strings(payload, "paths");
            Ok(Value::String(radar_queue_core::mq_paths_fingerprint(
                root, &paths,
            )))
        })()),
        "mq_refusal_paths" => Some((|| {
            let paths = vec_strings(payload, "paths");
            Ok(json!(radar_queue_core::mq_refusal_paths(&paths)))
        })()),
        "mq_bounded_paths" => Some((|| {
            let paths = vec_strings(payload, "paths");
            let max_paths = opt_usize(payload, "max_paths", 64);
            let max_bytes = opt_usize(payload, "max_bytes", 8192);
            Ok(json!(radar_queue_core::mq_bounded_paths(
                &paths, max_paths, max_bytes
            )))
        })()),
        "mq_classify" => Some((|| {
            let res = payload.get("result").unwrap_or(&Value::Null);
            Ok(Value::String(radar_queue_core::mq_classify(res).to_owned()))
        })()),
        "mq_repair_accepted" => Some((|| {
            let rec = payload.get("record").unwrap_or(&Value::Null);
            Ok(Value::Bool(radar_queue_core::mq_repair_accepted(rec)))
        })()),
        "mq_repair_text" => Some((|| {
            let rec = payload.get("record").unwrap_or(&Value::Null);
            let trunk_branch = opt_str(payload, "trunk_branch").unwrap_or("main");
            let max_paths = opt_usize(payload, "max_paths", 64);
            let max_bytes = opt_usize(payload, "max_bytes", 8192);
            Ok(Value::String(radar_queue_core::mq_repair_text(
                rec,
                trunk_branch,
                max_paths,
                max_bytes,
            )))
        })()),
        "lane_format_lanes" => Some((|| {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let bound = opt_str(payload, "bound").unwrap_or("");
            Ok(json!(radar_queue_core::lane_format_lanes(&rows, bound)))
        })()),
        "lane_format_cleanup" => Some((|| {
            let res = payload.get("result").unwrap_or(&Value::Null);
            Ok(json!(radar_queue_core::lane_format_cleanup(res)))
        })()),
        "lane_format_queue" => Some((|| {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(json!(radar_queue_core::lane_format_queue(&rows)))
        })()),

        // ── landing_core ─────────────────────────────────────────────────
        "cl_parse_changes" => Some((|| {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            Ok(Value::Array(landing_core::cl_parse_changes(stdout)))
        })()),
        "cl_check_staged" => Some((|| {
            let listed = opt_str(payload, "listed").unwrap_or("");
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(json!(landing_core::cl_check_staged(listed, &steps)))
        })()),
        "lanes_is_checkpoint_body" => Some((|| {
            let body = opt_str(payload, "body").unwrap_or("");
            let trailer = opt_str(payload, "trailer").unwrap_or("Tofu-Lane-Checkpoint:");
            Ok(Value::Bool(landing_core::lanes_is_checkpoint_body(
                body, trailer,
            )))
        })()),
        "lanes_parse_reflog_trees" => Some((|| {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            Ok(Value::Object(landing_core::lanes_parse_reflog_trees(
                stdout,
            )))
        })()),
        "lanes_parse_checkouts" => Some((|| {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            Ok(Value::Array(landing_core::lanes_parse_checkouts(stdout)))
        })()),
        "lanes_branch_slug" => Some((|| {
            let branch = opt_str(payload, "branch").unwrap_or("");
            Ok(Value::String(landing_core::lanes_branch_slug(branch)))
        })()),
        "imp_unit_of" => Some((|| {
            let q = opt_str(payload, "qualname").unwrap_or("");
            Ok(Value::String(landing_core::imp_unit_of(q)))
        })()),
        "imp_digest" => Some((|| {
            let t = opt_str(payload, "text").unwrap_or("");
            Ok(Value::String(landing_core::imp_digest(t)))
        })()),
        "imp_parse_ls_tree" => Some((|| {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            Ok(Value::Object(landing_core::imp_parse_ls_tree(stdout)))
        })()),
        "imp_tree_listings" => Some((|| {
            let paths = vec_strings(payload, "paths");
            let wanted = vec_strings(payload, "wanted_dirs");
            Ok(Value::Object(landing_core::imp_tree_listings(
                &paths, &wanted,
            )))
        })()),
        "imp_conftest_chain" => Some((|| {
            let test = req_str(payload, "test")?;
            let known: Option<HashSet<String>> =
                payload.get("paths").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            Ok(json!(landing_core::imp_conftest_chain(
                test,
                known.as_ref()
            )))
        })()),
        "cs_relative" => Some((|| {
            let root = req_str(payload, "root")?;
            let path = req_str(payload, "path")?;
            Ok(Value::String(landing_core::cs_relative(root, path)?))
        })()),
        "cs_entry_bytes" => Some((|| {
            let size = opt_i64(payload, "size", 0);
            let rel = req_str(payload, "relative")?;
            let alloc = opt_i64(payload, "allocated", 0);
            Ok(json!(landing_core::cs_entry_bytes(size, rel, alloc)))
        })()),
        "cs_validate_manifest" => Some((|| {
            let data = payload.get("data").unwrap_or(&Value::Null);
            let fmt = req_str(payload, "format")?;
            Ok(Value::Bool(landing_core::cs_validate_manifest(data, fmt)))
        })()),
        "cs_rewrite_bytes" => Some((|| {
            let raw_b64 = req_str(payload, "raw_b64")?;
            let repls: Vec<(String, String)> =
                map_strings(payload, "replacements").into_iter().collect();
            Ok(Value::String(landing_core::cs_rewrite_bytes(
                raw_b64, &repls,
            )?))
        })()),
        "cs_rewrite_withheld" => Some((|| {
            let w = payload.get("withheld").unwrap_or(&Value::Null);
            let repls = map_strings(payload, "replacements");
            Ok(landing_core::cs_rewrite_withheld(w, &repls))
        })()),
        "mod_default_live_action" => Some((|| {
            let mt = req_str(payload, "mod_type")?;
            let existed = opt_bool(payload, "existed", false);
            Ok(Value::String(landing_core::mod_default_live_action(
                mt, existed,
            )))
        })()),
        "mod_ordered_rows" => Some((|| {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Array(landing_core::mod_ordered_rows(rows)))
        })()),

        _ => crate::rpc_part2_heavy::dispatch_op_part2_heavy(op, payload),
    }
}

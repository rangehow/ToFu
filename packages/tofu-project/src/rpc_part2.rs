//! Part 2 `lib/project_mod/` RPC operation router.

use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::context_core;
use crate::copy_plan;
use crate::edit_text;
use crate::error::{ProjectError, ProjectResult};
use crate::grep_engine_plan;
use crate::ignore_coverage;
use crate::journal_core;
use crate::network_cmd;
use crate::post_edit_checks;
use crate::pycache_policy;
use crate::read_tools_core::{self, WithheldInfo};
use crate::rpc::RpcState;
use crate::run_cmd_core;
use crate::shell_find_core;
use crate::toolchains_core;
use crate::tools_display;
use crate::workspace_guards;
use crate::workspace_meta;

fn decode_b64(s: &str) -> ProjectResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))
}

fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn parse_string_pairs(payload: &Value, key: &str) -> Vec<(String, String)> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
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

fn parse_byte_pairs(payload: &Value, key: &str) -> ProjectResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(arr) = payload.get(key).and_then(Value::as_array) {
        for item in arr {
            if let Some(pair) = item.as_array() {
                if let (Some(a), Some(b)) = (
                    pair.first().and_then(Value::as_str),
                    pair.get(1).and_then(Value::as_str),
                ) {
                    out.push((decode_b64(a)?, decode_b64(b)?));
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn req_str<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field {key}")))
}

pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub(crate) fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub(crate) fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

pub(crate) fn opt_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

pub(crate) fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

pub(crate) fn vec_strings(payload: &Value, key: &str) -> Vec<String> {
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

pub(crate) fn map_strings(payload: &Value, key: &str) -> BTreeMap<String, String> {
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

#[allow(clippy::redundant_closure_call)]
pub fn dispatch_op_part2(
    state: &mut RpcState,
    op: &str,
    payload: &Value,
) -> Option<ProjectResult<Value>> {
    match op {
        // ── write_tools/_ops diff ladder ─────────────────────────────────
        "ops_indent_tolerant_splice" => Some((|| {
            let norm_content = req_str(payload, "norm_content")?;
            let norm_search = req_str(payload, "norm_search")?;
            let replace = req_str(payload, "replace")?;
            let replace_all = opt_bool(payload, "replace_all", false);
            let decode = opt_bool(payload, "decode", false);
            let rel_path = opt_str(payload, "rel_path").unwrap_or("");
            Ok(edit_text::indent_tolerant_splice(
                norm_content,
                norm_search,
                replace,
                replace_all,
                decode,
                rel_path,
            ))
        })()),
        "ops_compute_diff" => Some((|| {
            let content = req_str(payload, "content")?;
            let rel_path = opt_str(payload, "rel_path").unwrap_or("");
            let search = req_str(payload, "search")?;
            let replace = req_str(payload, "replace")?;
            let replace_all = opt_bool(payload, "replace_all", false);
            Ok(edit_text::compute_diff(
                content,
                rel_path,
                search,
                replace,
                replace_all,
            ))
        })()),
        "ops_pure_addition_stats" => Some((|| {
            let search = req_str(payload, "search")?;
            let replace = req_str(payload, "replace")?;
            Ok(edit_text::pure_addition_stats(search, replace).unwrap_or(Value::Null))
        })()),
        "ops_invalid_edit_entry_msg" => Some((|| {
            let i = opt_usize(payload, "i", 0);
            let is_str = opt_bool(payload, "is_str", false);
            let type_name = opt_str(payload, "type_name").unwrap_or("unknown");
            let expected = opt_str(payload, "expected").unwrap_or("{path, search, replace}");
            Ok(Value::String(edit_text::invalid_edit_entry_msg(
                i, is_str, type_name, expected,
            )))
        })()),

        // ── write_tools/_post_edit_checks ────────────────────────────────
        "pec_blank_jsonc" => Some((|| {
            let text = req_str(payload, "text")?;
            Ok(Value::String(post_edit_checks::blank_jsonc(text)))
        })()),
        "pec_json_parses" => Some((|| {
            let text = req_str(payload, "text")?;
            Ok(post_edit_checks::json_parses_to_value(text))
        })()),
        "pec_json_check" => Some((|| {
            let rel_path = req_str(payload, "rel_path")?;
            let before_text = opt_str(payload, "before_text");
            let new_text = req_str(payload, "new_text")?;
            Ok(Value::String(post_edit_checks::json_check(
                rel_path,
                before_text,
                new_text,
            )))
        })()),
        "pec_c_language_for" => Some((|| {
            let rel_path = req_str(payload, "rel_path")?;
            Ok(post_edit_checks::c_language_for(rel_path)
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null))
        })()),
        "pec_ccdb_entry" => Some((|| {
            let abs_path = req_str(payload, "abs_path")?;
            Ok(match state.ccdb_cache.entry(abs_path) {
                Some((dir, args, target)) => json!([dir, args, target]),
                None => Value::Null,
            })
        })()),
        "pec_ccdb_load" => Some((|| {
            let json_path = req_str(payload, "json_path")?;
            Ok(match state.ccdb_cache.load(json_path) {
                Some(m) => {
                    let obj: serde_json::Map<String, Value> = m
                        .iter()
                        .map(|(k, (d, a))| (k.clone(), json!([d, a])))
                        .collect();
                    Value::Object(obj)
                }
                None => Value::Null,
            })
        })()),
        "pec_ccdb_clear" => Some((|| {
            state.ccdb_cache.clear();
            Ok(Value::Null)
        })()),
        "pec_sanitize_db_args" => Some((|| {
            let args = vec_strings(payload, "args");
            let directory = req_str(payload, "directory")?;
            let src_abs_norm = req_str(payload, "src_abs_norm")?;
            Ok(
                match post_edit_checks::sanitize_db_args(&args, directory, src_abs_norm) {
                    Some(v) => json!(v),
                    None => Value::Null,
                },
            )
        })()),
        "pec_classify_c_diagnostics" => Some((|| {
            let stderr = opt_str(payload, "stderr").unwrap_or("");
            let returncode = opt_i64(payload, "returncode", 0);
            Ok(
                match post_edit_checks::classify_c_diagnostics(stderr, returncode) {
                    Some(v) => json!(v),
                    None => Value::Null,
                },
            )
        })()),
        "pec_format_c_warning" => Some((|| {
            let rel_path = req_str(payload, "rel_path")?;
            let compiler = req_str(payload, "compiler")?;
            let is_new = opt_bool(payload, "is_new", false);
            let diags: Vec<(usize, String)> = payload
                .get("diags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            let line = pair.first()?.as_u64()? as usize;
                            let msg = pair.get(1)?.as_str()?.to_owned();
                            Some((line, msg))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(post_edit_checks::format_c_warning(
                rel_path, compiler, &diags, is_new,
            )))
        })()),

        // ── copy_engine ──────────────────────────────────────────────────
        "copy_parse_argv" => Some((|| {
            let argv = vec_strings(payload, "argv");
            Ok(match copy_plan::parse_cp_argv(&argv) {
                Some(p) => serde_json::to_value(p).expect("serialize copy plan"),
                None => Value::Null,
            })
        })()),
        "copy_plan_splice" => Some((|| {
            let command = req_str(payload, "command")?;
            let python_exe = req_str(payload, "python_exe")?;
            let helper_path = req_str(payload, "helper_path")?;
            let workers = opt_usize(payload, "workers", 1);
            Ok(
                match copy_plan::plan_cp_splice(command, python_exe, helper_path, workers) {
                    Some(s) => Value::String(s),
                    None => Value::Null,
                },
            )
        })()),

        // ── grep_engine ──────────────────────────────────────────────────
        "grep_engine_parse_record_line" => Some((|| {
            let line = req_str(payload, "line")?;
            let (p, n) = grep_engine_plan::parse_record_line(line);
            Ok(json!([p, n]))
        })()),
        "grep_engine_inject_excludes" => Some((|| {
            let program = req_str(payload, "program")?;
            let argv = vec_strings(payload, "argv");
            let exclude_dirs = vec_strings(payload, "exclude_dirs");
            Ok(json!(grep_engine_plan::inject_safe_excludes(
                program,
                &argv,
                &exclude_dirs
            )))
        })()),
        "grep_engine_raw_rg_argv" => Some((|| {
            let program = req_str(payload, "program")?;
            let argv = vec_strings(payload, "argv");
            let cwd = req_str(payload, "cwd")?;
            let safe_excludes = vec_strings(payload, "safe_excludes");
            Ok(json!(grep_engine_plan::raw_grep_rg_argv(
                program,
                &argv,
                cwd,
                &safe_excludes
            )))
        })()),

        // ── python_bytecode_cache ────────────────────────────────────────
        "pycache_parse_mode" => Some((|| {
            let raw = opt_str(payload, "raw").unwrap_or("auto");
            Ok(Value::String(
                pycache_policy::parse_cache_mode(raw).to_owned(),
            ))
        })()),
        "pycache_bounded_int" => Some((|| {
            let raw = opt_str(payload, "raw").unwrap_or("");
            let default = opt_i64(payload, "default", 0);
            let minimum = opt_i64(payload, "minimum", i64::MIN);
            let maximum = opt_i64(payload, "maximum", i64::MAX);
            Ok(json!(pycache_policy::bounded_int(
                raw, default, minimum, maximum
            )))
        })()),
        "pycache_has_shell_control" => Some((|| {
            let source = req_str(payload, "source")?;
            Ok(Value::Bool(pycache_policy::has_shell_control_syntax(
                source,
            )))
        })()),
        "pycache_parse_workload" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match pycache_policy::parse_python_workload(command) {
                Some(argv) => json!(argv),
                None => Value::Null,
            })
        })()),
        "pycache_auto_seed" => Some((|| {
            let argv = vec_strings(payload, "argv");
            Ok(Value::Bool(pycache_policy::auto_seed_workload(&argv)))
        })()),
        "pycache_short_hash" => Some((|| {
            let value = req_str(payload, "value")?;
            let length = opt_usize(payload, "length", 16);
            Ok(Value::String(pycache_policy::short_hash(value, length)))
        })()),
        "pycache_namespace_name" => Some((|| {
            let owner_user_id = opt_i64(payload, "owner_user_id", 0);
            let workspace = req_str(payload, "workspace")?;
            let ws_dev = payload.get("ws_dev").and_then(Value::as_u64).unwrap_or(0);
            let ws_ino = payload.get("ws_ino").and_then(Value::as_u64).unwrap_or(0);
            let interpreter = req_str(payload, "interpreter")?;
            let ip_dev = payload.get("ip_dev").and_then(Value::as_u64).unwrap_or(0);
            let ip_ino = payload.get("ip_ino").and_then(Value::as_u64).unwrap_or(0);
            let ip_size = payload.get("ip_size").and_then(Value::as_u64).unwrap_or(0);
            let ip_mtime_ns = payload
                .get("ip_mtime_ns")
                .and_then(Value::as_i64)
                .map(|v| v as i128)
                .unwrap_or(0);
            let virtual_env = opt_str(payload, "virtual_env").unwrap_or("");
            Ok(Value::String(pycache_policy::namespace_name_from_stats(
                owner_user_id,
                workspace,
                ws_dev,
                ws_ino,
                interpreter,
                ip_dev,
                ip_ino,
                ip_size,
                ip_mtime_ns,
                virtual_env,
            )))
        })()),

        // ── network_command ──────────────────────────────────────────────
        "netcmd_route_target_key" => Some((|| {
            let url = opt_str(payload, "url").unwrap_or("");
            Ok(Value::String(network_cmd::route_target_key(url)))
        })()),
        "netcmd_effective_mode" => Some((|| {
            let raw = opt_str(payload, "raw").unwrap_or("auto");
            Ok(Value::String(network_cmd::effective_mode(raw).to_owned()))
        })()),
        "netcmd_split_command_words" => Some((|| {
            let segment = opt_str(payload, "segment").unwrap_or("");
            let posix = opt_bool(payload, "posix", true);
            let (words, assigns) = network_cmd::split_command_words(segment, posix);
            Ok(json!([words, assigns]))
        })()),
        "netcmd_contains_explicit_route" => Some((|| {
            let words = vec_strings(payload, "words");
            let assigns = map_strings(payload, "assignments");
            Ok(Value::Bool(network_cmd::contains_explicit_route(
                &words, &assigns,
            )))
        })()),
        "netcmd_ssh_command_port" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match network_cmd::ssh_command_port(command) {
                Some(p) => json!(p),
                None => Value::Null,
            })
        })()),
        "netcmd_parse_ssh_g" => Some((|| {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let host = req_str(payload, "host")?;
            let effective_port = payload
                .get("effective_port")
                .and_then(Value::as_u64)
                .map(|p| p as u16);
            let (h, p, owned) = network_cmd::parse_ssh_g_output(stdout, host, effective_port);
            Ok(json!([h, p, owned]))
        })()),
        "netcmd_sanitized_http_probe_url" => Some((|| {
            let raw_url = req_str(payload, "raw_url")?;
            let command_kind = req_str(payload, "command_kind")?;
            match network_cmd::sanitized_http_probe_url(raw_url, command_kind) {
                Some(t) => Ok(serde_json::to_value(t).expect("serialize target")),
                None => Err(ProjectError::value("invalid HTTP URL")),
            }
        })()),
        "netcmd_extract_url_target" => Some((|| {
            let token = req_str(payload, "token")?;
            let command_kind = req_str(payload, "command_kind")?;
            let ssh_command = opt_str(payload, "ssh_command").unwrap_or("");
            Ok(serde_json::to_value(network_cmd::extract_url_target(
                token,
                command_kind,
                ssh_command,
            ))
            .expect("serialize extraction"))
        })()),
        "netcmd_extract_git_target" => Some((|| {
            let words = vec_strings(payload, "words");
            let assigns = map_strings(payload, "assignments");
            Ok(
                serde_json::to_value(network_cmd::extract_git_target(&words, &assigns))
                    .expect("serialize extraction"),
            )
        })()),
        "netcmd_extract_http_targets" => Some((|| {
            let words = vec_strings(payload, "words");
            Ok(
                serde_json::to_value(network_cmd::extract_http_command_targets(&words))
                    .expect("serialize http targets"),
            )
        })()),
        "netcmd_inherited_ssh_allows_proxy" => Some((|| {
            let cmd = opt_str(payload, "inherited_ssh_command").unwrap_or("");
            let (ok, port) = network_cmd::inherited_ssh_allows_proxy(cmd);
            Ok(json!([ok, port]))
        })()),
        "netcmd_classify_output" => Some((|| {
            let output = opt_str(payload, "output").unwrap_or("");
            Ok(Value::String(
                network_cmd::classify_network_output(output).to_owned(),
            ))
        })()),
        "netcmd_insert_annotations" => Some((|| {
            let output = opt_str(payload, "output").unwrap_or("");
            let annotations = vec_strings(payload, "annotations");
            Ok(Value::String(network_cmd::insert_annotations(
                output,
                &annotations,
            )))
        })()),
        "netcmd_finalize_output" => Some((|| {
            let mode = req_str(payload, "mode")?;
            let route_id = req_str(payload, "route_id")?;
            let display_origin = req_str(payload, "display_origin")?;
            let decision_reason = req_str(payload, "decision_reason")?;
            let probe_ms = opt_f64(payload, "probe_ms", 0.0);
            let is_package = opt_bool(payload, "is_package", false);
            let output = opt_str(payload, "output").unwrap_or("");
            let (outcome, route_ok, rendered) = network_cmd::finalize_network_output(
                mode,
                route_id,
                display_origin,
                decision_reason,
                probe_ms,
                is_package,
                output,
            );
            Ok(json!({
                "outcome": outcome,
                "route_ok": route_ok,
                "rendered": rendered,
            }))
        })()),
        "netcmd_format_preflight_failure" => Some((|| {
            let command = req_str(payload, "command")?;
            let display_origin = req_str(payload, "display_origin")?;
            let error = req_str(payload, "error")?;
            let attempted = vec_strings(payload, "attempted_route_ids");
            Ok(Value::String(
                network_cmd::format_network_preflight_failure(
                    command,
                    display_origin,
                    error,
                    &attempted,
                ),
            ))
        })()),

        // ── workspace_guards ─────────────────────────────────────────────
        "guard_task_is_remote" => Some((|| {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(Value::Bool(workspace_guards::task_is_remote(task)))
        })()),
        "guard_within_roots" => Some((|| {
            let real_target = req_str(payload, "real_target")?;
            let real_roots = vec_strings(payload, "real_roots");
            Ok(Value::Bool(workspace_guards::within_registered_roots(
                real_target,
                &real_roots,
            )))
        })()),
        "guard_check_abs_access" => Some((|| {
            let kind = req_str(payload, "kind")?;
            let raw_path = req_str(payload, "raw_path")?;
            let real_target = req_str(payload, "real_target")?;
            let real_roots = vec_strings(payload, "real_roots");
            workspace_guards::check_abs_access(kind, raw_path, real_target, &real_roots)?;
            Ok(Value::Bool(true))
        })()),
        "guard_parse_workspace_mode" => Some((|| {
            let value = req_str(payload, "value")?;
            let source = req_str(payload, "source")?;
            Ok(Value::String(
                workspace_guards::parse_workspace_mode(value, source)?.to_owned(),
            ))
        })()),
        "guard_parse_git_workspace_mode" => Some((|| {
            let returncode = opt_i64(payload, "returncode", 0);
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let stderr = opt_str(payload, "stderr").unwrap_or("");
            Ok(Value::String(
                workspace_guards::parse_git_workspace_mode(returncode, stdout, stderr)?.to_owned(),
            ))
        })()),
        "guard_parse_namespaced_root" => Some((|| {
            let rel_path = opt_str(payload, "rel_path").unwrap_or("");
            Ok(
                match workspace_guards::looks_like_namespaced_root(rel_path) {
                    Some((name, rest)) => json!([name, rest]),
                    None => Value::Null,
                },
            )
        })()),
        "guard_format_unknown_root_error" => Some((|| {
            let name = req_str(payload, "name")?;
            let rel_path = req_str(payload, "rel_path")?;
            let detail = req_str(payload, "detail")?;
            let base_path = req_str(payload, "base_path")?;
            Ok(Value::String(workspace_guards::format_unknown_root_error(
                name, rel_path, detail, base_path,
            )))
        })()),
        "cmdlog_identity" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            let (sz, digest) = workspace_guards::command_identity(command);
            Ok(json!([sz, digest]))
        })()),
        "cmdlog_deepest_root" => Some((|| {
            let abs_cwd = opt_str(payload, "abs_cwd").unwrap_or("");
            let roots: Vec<(String, String)> = payload
                .get("roots")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            Some((
                                pair.first()?.as_str()?.to_owned(),
                                pair.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(workspace_guards::deepest_root_name(
                abs_cwd, &roots,
            )))
        })()),
        "cmdlog_format_fields" => Some((|| {
            let command = opt_str(payload, "command");
            let root = opt_str(payload, "root").unwrap_or("");
            let conv = opt_str(payload, "conv").unwrap_or("");
            let turn = opt_str(payload, "turn").unwrap_or("");
            let call_id = opt_str(payload, "call_id").unwrap_or("");
            Ok(Value::String(workspace_guards::format_command_log_fields(
                command, root, conv, turn, call_id,
            )))
        })()),

        // ── run_command core ─────────────────────────────────────────────
        "runcmd_looks_like_python" => Some((|| {
            let cmd = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(run_cmd_core::looks_like_python_command(cmd)))
        })()),
        "runcmd_has_dynamic_syntax" => Some((|| {
            let src = opt_str(payload, "source").unwrap_or("");
            Ok(Value::Bool(run_cmd_core::has_dynamic_shell_syntax(src)))
        })()),
        "runcmd_safe_rel_path" => Some((|| {
            let p = opt_str(payload, "path").unwrap_or("");
            Ok(run_cmd_core::safe_fast_path_relative_path(p)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "runcmd_parse_safe_ls" => Some((|| {
            let cmd = opt_str(payload, "command").unwrap_or("");
            Ok(run_cmd_core::parse_safe_directory_listing_command(cmd).unwrap_or(Value::Null))
        })()),
        "runcmd_parse_find_tail" => Some((|| {
            let segs = vec_strings(payload, "tail_segments");
            Ok(match run_cmd_core::parse_find_tail_ops(&segs) {
                Some(v) => Value::Array(v),
                None => Value::Null,
            })
        })()),
        "runcmd_parse_safe_find" => Some((|| {
            let cmd = opt_str(payload, "command").unwrap_or("");
            Ok(run_cmd_core::parse_safe_file_find_command(cmd).unwrap_or(Value::Null))
        })()),
        "runcmd_parse_timeout_help" => Some((|| {
            let text = opt_str(payload, "help_text").unwrap_or("");
            Ok(json!(run_cmd_core::parse_timeout_help_args(text)))
        })()),
        "runcmd_trash_root" => Some((|| {
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            Ok(Value::String(run_cmd_core::trash_workspace_root(cwd)))
        })()),
        "runcmd_wrap_rm_trash" => Some((|| {
            let cmd = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            let trash_dir = opt_str(payload, "trash_dirname").unwrap_or(".tofu_trash");
            let ttl_days = opt_i64(payload, "ttl_days", 7);
            let enabled = opt_bool(payload, "enabled", true);
            Ok(Value::String(run_cmd_core::maybe_wrap_rm_with_trash(
                cmd, cwd, trash_dir, ttl_days, enabled,
            )))
        })()),
        "runcmd_snapshot_scope_targets" => Some((|| {
            let targets = payload
                .get("write_targets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let max_targets = opt_usize(payload, "max_targets", 64);
            Ok(
                match run_cmd_core::snapshot_scope_rel_targets(&targets, max_targets) {
                    Some(v) => json!(v),
                    None => Value::Null,
                },
            )
        })()),
        "runcmd_diff_snapshots" => Some((|| {
            let before_obj = payload
                .get("before")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let after_obj = payload
                .get("after")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let before: BTreeMap<String, Value> = before_obj.into_iter().collect();
            let after: BTreeMap<String, Value> = after_obj.into_iter().collect();
            let before_complete = opt_bool(payload, "before_complete", true);
            let after_complete = opt_bool(payload, "after_complete", true);
            Ok(Value::Array(run_cmd_core::diff_snapshots(
                &before,
                before_complete,
                &after,
                after_complete,
            )))
        })()),
        "runcmd_display_command" => Some((|| {
            let cmd = opt_str(payload, "command").unwrap_or("");
            Ok(Value::String(run_cmd_core::display_command(cmd)))
        })()),
        "runcmd_redact_text" => Some((|| {
            let text = opt_str(payload, "text").unwrap_or("");
            let pairs = parse_string_pairs(payload, "pairs");
            Ok(Value::String(run_cmd_core::redact_text(text, &pairs)))
        })()),
        "runcmd_redact_stream_text" => Some((|| {
            let pending = opt_str(payload, "pending").unwrap_or("");
            let chunk = opt_str(payload, "chunk").unwrap_or("");
            let pairs = parse_string_pairs(payload, "pairs");
            let (emitted, next) = run_cmd_core::redact_stream_feed_text(pending, chunk, &pairs);
            Ok(json!([emitted, next]))
        })()),
        "runcmd_redact_stream_bytes" => Some((|| {
            let pending = decode_b64(opt_str(payload, "pending_b64").unwrap_or(""))?;
            let chunk = decode_b64(opt_str(payload, "chunk_b64").unwrap_or(""))?;
            let pairs = parse_byte_pairs(payload, "pairs_b64")?;
            let (emitted, next) = run_cmd_core::redact_stream_feed_bytes(&pending, &chunk, &pairs);
            Ok(json!([encode_b64(&emitted), encode_b64(&next)]))
        })()),
        "runcmd_redact_cut_bytes" => Some((|| {
            let head = decode_b64(opt_str(payload, "head_b64").unwrap_or(""))?;
            let tail = decode_b64(opt_str(payload, "tail_b64").unwrap_or(""))?;
            let pairs = parse_byte_pairs(payload, "pairs_b64")?;
            let (h, t) = run_cmd_core::redact_cut_bytes(&head, &tail, &pairs);
            Ok(json!([encode_b64(&h), encode_b64(&t)]))
        })()),
        "rc_capture_new" => Some((|| {
            let limit = opt_usize(payload, "limit", 25_000);
            let pairs = parse_byte_pairs(payload, "pairs_b64")?;
            // Cap retained handles at 4096 so a long-lived daemon stays bounded.
            if state.captures.len() >= 4096 {
                if let Some(&oldest) = state.captures.keys().min() {
                    state.captures.remove(&oldest);
                }
            }
            state.next_capture_handle += 1;
            let handle = state.next_capture_handle;
            state
                .captures
                .insert(handle, run_cmd_core::BoundedCapture::new(limit, pairs));
            Ok(json!(handle))
        })()),
        "rc_capture_append" => Some((|| {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| ProjectError::value("missing capture handle"))?;
            let chunk = decode_b64(opt_str(payload, "chunk_b64").unwrap_or(""))?;
            let capture = state
                .captures
                .get_mut(&handle)
                .ok_or_else(|| ProjectError::value("unknown capture handle"))?;
            capture.append(&chunk);
            Ok(Value::Null)
        })()),
        "rc_capture_render" => Some((|| {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| ProjectError::value("missing capture handle"))?;
            let capture = state
                .captures
                .get(&handle)
                .ok_or_else(|| ProjectError::value("unknown capture handle"))?;
            Ok(Value::String(encode_b64(&capture.render())))
        })()),
        "rc_capture_free" => Some((|| {
            let handle = payload
                .get("handle")
                .and_then(Value::as_u64)
                .ok_or_else(|| ProjectError::value("missing capture handle"))?;
            state.captures.remove(&handle);
            Ok(Value::Null)
        })()),
        "rc_credential_pairs" => Some((|| {
            let markers: HashMap<String, String> =
                map_strings(payload, "markers").into_iter().collect();
            let (text_pairs, b64_pairs) = run_cmd_core::credential_pairs(&markers);
            Ok(json!({
                "text_pairs": text_pairs
                    .into_iter()
                    .map(|(value, marker)| json!([value, marker]))
                    .collect::<Vec<_>>(),
                "b64_pairs": b64_pairs
                    .into_iter()
                    .map(|(value, marker)| json!([value, marker]))
                    .collect::<Vec<_>>(),
            }))
        })()),
        "runcmd_split_group_warnings" => Some((|| {
            let result = opt_str(payload, "result").unwrap_or("");
            let (body, warnings) = run_cmd_core::split_group_warnings(result);
            Ok(json!([body, warnings]))
        })()),
        "rc_format_retirement_incomplete" => Some((|| {
            let pgid = opt_i64(payload, "pgid", 0);
            Ok(Value::String(run_cmd_core::format_retirement_incomplete(
                pgid,
            )))
        })()),
        "rc_network_probe_execution_source" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            let original = opt_str(payload, "original");
            let planned = req_str(payload, "planned")?;
            Ok(
                match run_cmd_core::network_probe_execution_source(command, original, planned) {
                    Some(source) => Value::String(source),
                    None => Value::Null,
                },
            )
        })()),
        "runcmd_format_output" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let stderr = opt_str(payload, "stderr").unwrap_or("");
            let exit_code = opt_i64(payload, "exit_code", 0);
            let timed_out = opt_bool(payload, "timed_out", false);
            let aborted = opt_bool(payload, "aborted", false);
            let interrupted_by = opt_str(payload, "interrupted_by").unwrap_or("");
            let notices = vec_strings(payload, "notices");
            let max_output = opt_usize(payload, "max_output", 25000);
            let redact_pairs = parse_string_pairs(payload, "redact_pairs");
            Ok(Value::String(run_cmd_core::format_run_output(
                command,
                stdout,
                stderr,
                exit_code,
                timed_out,
                aborted,
                interrupted_by,
                &notices,
                max_output,
                &redact_pairs,
            )))
        })()),
        "runcmd_format_invalid_cwd" => Some((|| {
            let base = req_str(payload, "base")?;
            let command = req_str(payload, "command")?;
            let abs_base = req_str(payload, "abs_base")?;
            let registered: Vec<(String, String, String)> = payload
                .get("registered")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let a = item.as_array()?;
                            Some((
                                a.first()?.as_str()?.to_owned(),
                                a.get(1)?.as_str()?.to_owned(),
                                a.get(2)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(run_cmd_core::format_invalid_cwd_error(
                base,
                command,
                abs_base,
                &registered,
            )))
        })()),
        "runcmd_harden_grep" => Some((|| {
            let command = opt_str(payload, "command").unwrap_or("");
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            Ok(Value::String(run_cmd_core::maybe_harden_grep_command(
                command,
                &ignore_dirs,
            )))
        })()),

        // ── read_tools core ──────────────────────────────────────────────
        "read_extract_symbols" => Some((|| {
            let text = opt_str(payload, "text").unwrap_or("");
            let ext = opt_str(payload, "ext").unwrap_or("");
            let max_symbols = opt_usize(payload, "max_symbols", 20);
            Ok(Value::String(read_tools_core::extract_symbols(
                text,
                ext,
                max_symbols,
            )))
        })()),
        "read_normalize_line_range" => Some((|| {
            let sl = payload.get("start_line").and_then(Value::as_i64);
            let el = payload.get("end_line").and_then(Value::as_i64);
            let (s, e, swapped) = read_tools_core::normalize_line_range(sl, el);
            Ok(json!([s, e, swapped]))
        })()),
        "read_format_glob_rejection" => Some((|| {
            let field = req_str(payload, "field")?;
            let glob = req_str(payload, "glob")?;
            let error = req_str(payload, "error")?;
            Ok(Value::String(read_tools_core::format_glob_rejection(
                field, glob, error,
            )))
        })()),
        "read_format_backend_rejection" => Some((|| {
            let stderr = opt_str(payload, "stderr").unwrap_or("");
            let backend = req_str(payload, "backend")?;
            Ok(Value::String(read_tools_core::format_backend_rejection(
                stderr, backend,
            )))
        })()),
        "read_parse_display_match" => Some((|| {
            let stripped = opt_str(payload, "stripped").unwrap_or("");
            let (p, n) = read_tools_core::parse_display_match(stripped);
            Ok(json!([p, n]))
        })()),
        "read_group_grep_lines" => Some((|| {
            let rel_lines = vec_strings(payload, "rel_lines");
            Ok(json!(read_tools_core::group_grep_lines(&rel_lines)))
        })()),
        "read_format_grep_output" => Some((|| {
            let base = opt_str(payload, "base").unwrap_or("");
            let raw_output = opt_str(payload, "raw_output").unwrap_or("");
            let pattern = opt_str(payload, "pattern").unwrap_or("");
            let include = opt_str(payload, "include");
            let ctx_n = opt_usize(payload, "ctx_n", 0);
            let cap = opt_usize(payload, "cap", 50);
            let count_only = opt_bool(payload, "count_only", false);
            let withheld = payload.get("withheld").and_then(WithheldInfo::from_value);
            let from_line = payload
                .get("from_line")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            Ok(Value::String(read_tools_core::format_grep_output(
                base,
                raw_output,
                pattern,
                include,
                ctx_n,
                cap,
                count_only,
                withheld.as_ref(),
                from_line,
            )))
        })()),
        "read_grep_was_truncated" => Some((|| {
            let result = opt_str(payload, "result").unwrap_or("");
            Ok(Value::Bool(read_tools_core::grep_result_was_truncated(
                result,
            )))
        })()),
        "read_load_gitignore_dirs" => Some((|| {
            let path = req_str(payload, "gitignore_path")?;
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            Ok(json!(read_tools_core::load_gitignore_dirs(
                path,
                &ignore_dirs
            )))
        })()),
        "read_load_gitignore_patterns" => Some((|| {
            let base = req_str(payload, "base")?;
            let rule_files = vec_strings(payload, "ignore_rule_files");
            Ok(json!(read_tools_core::load_gitignore_patterns(
                base,
                &rule_files
            )))
        })()),
        "read_gitignore_match" => Some((|| {
            let rel_path = req_str(payload, "rel_path")?;
            let is_dir = opt_bool(payload, "is_dir", false);
            let patterns: Vec<(String, bool)> = payload
                .get("patterns")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            Some((pair.first()?.as_str()?.to_owned(), pair.get(1)?.as_bool()?))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Bool(read_tools_core::gitignore_match(
                rel_path, is_dir, &patterns,
            )))
        })()),
        "read_build_rg_cmd" => Some((|| {
            let base = opt_str(payload, "base").unwrap_or("");
            let target = req_str(payload, "target")?;
            let pattern = req_str(payload, "pattern")?;
            let include = opt_str(payload, "include");
            let ctx_n = opt_usize(payload, "ctx_n", 0);
            let count_only = opt_bool(payload, "count_only", false);
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            Ok(json!(read_tools_core::build_rg_cmd(
                base,
                target,
                pattern,
                include,
                ctx_n,
                count_only,
                &ignore_dirs
            )))
        })()),
        "read_build_grep_cmd" => Some((|| {
            let base = opt_str(payload, "base").unwrap_or("");
            let target = req_str(payload, "target")?;
            let pattern = req_str(payload, "pattern")?;
            let include = opt_str(payload, "include");
            let ctx_n = opt_usize(payload, "ctx_n", 0);
            let count_only = opt_bool(payload, "count_only", false);
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            let argv_budget = opt_usize(payload, "argv_budget", 65536);
            let rule_files = vec_strings(payload, "ignore_rule_files");
            let res = read_tools_core::build_grep_cmd(
                base,
                target,
                pattern,
                include,
                ctx_n,
                count_only,
                &ignore_dirs,
                argv_budget,
                &rule_files,
            )?;
            Ok(res.map(|v| json!(v)).unwrap_or(Value::Null))
        })()),
        "read_merge_withheld" => Some((|| {
            let base_w = payload.get("base_w").and_then(WithheldInfo::from_value);
            let extra = payload.get("extra").and_then(WithheldInfo::from_value);
            Ok(read_tools_core::merge_withheld(base_w, extra)
                .map(|w| w.to_value())
                .unwrap_or(Value::Null))
        })()),
        "read_format_circuit_open" => Some((|| {
            let base_abs = req_str(payload, "base_abs")?;
            let target_abs = req_str(payload, "target_abs")?;
            let include = opt_str(payload, "include");
            let remaining_seconds = opt_f64(payload, "remaining_seconds", 0.0);
            Ok(Value::String(read_tools_core::format_grep_circuit_open(
                base_abs,
                target_abs,
                include,
                remaining_seconds,
            )))
        })()),
        "read_scan_dir_entries" => Some((|| {
            let target = req_str(payload, "target")?;
            let show_hidden = opt_bool(payload, "show_hidden", false);
            let include_dir_stat = opt_bool(payload, "include_directory_stat", false);
            let respect_ignores = opt_bool(payload, "respect_project_ignores", true);
            let include_non_regular = opt_bool(payload, "include_non_regular", false);
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            let scan_limit = opt_usize(payload, "scan_limit", 10_000);
            let entry_limit = opt_usize(payload, "entry_limit", 1_000);
            match read_tools_core::scan_directory_entries(
                target,
                show_hidden,
                include_dir_stat,
                respect_ignores,
                include_non_regular,
                &ignore_dirs,
                scan_limit,
                entry_limit,
            ) {
                Ok((rows, truncated, scanned)) => Ok(json!([rows, truncated, scanned])),
                Err(e) => Err(ProjectError::runtime(e)),
            }
        })()),
        "read_fallback_grep" => Some((|| {
            let base = req_str(payload, "base")?;
            let target = req_str(payload, "target")?;
            let pattern = req_str(payload, "pattern")?;
            let include = opt_str(payload, "include");
            let cap = opt_usize(payload, "cap", 50);
            let count_only = opt_bool(payload, "count_only", false);
            let from_line = payload
                .get("from_line")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let timeout_s = opt_f64(payload, "timeout_s", 40.0);
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            let ignore_files = vec_strings(payload, "ignore_files");
            let binary_exts = vec_strings(payload, "binary_exts");
            let rule_files = vec_strings(payload, "ignore_rule_files");
            Ok(Value::String(read_tools_core::fallback_grep(
                base,
                target,
                pattern,
                include,
                cap,
                count_only,
                from_line,
                timeout_s,
                &ignore_dirs,
                &ignore_files,
                &binary_exts,
                &rule_files,
            )?))
        })()),
        "read_fallback_find" => Some((|| {
            let target = req_str(payload, "target")?;
            let base = req_str(payload, "base")?;
            let pattern = req_str(payload, "pattern")?;
            let cap = opt_usize(payload, "cap", 200);
            let case_sensitive = opt_bool(payload, "case_sensitive", false);
            let respect_ignores = opt_bool(payload, "respect_project_ignores", true);
            let shell_glob = opt_bool(payload, "shell_glob", false);
            let timeout_s = opt_f64(payload, "timeout_s", 30.0);
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            let rule_files = vec_strings(payload, "ignore_rule_files");
            Ok(Value::Array(read_tools_core::fallback_find(
                target,
                base,
                pattern,
                cap,
                case_sensitive,
                respect_ignores,
                shell_glob,
                timeout_s,
                &ignore_dirs,
                &rule_files,
            )?))
        })()),

        // ── tools display ────────────────────────────────────────────────
        "tools_project_display" => Some((|| {
            let fn_name = req_str(payload, "fn_name")?;
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let attachments = map_strings(payload, "attachment_names");
            Ok(Value::String(tools_display::project_tool_display(
                fn_name,
                fn_args,
                &attachments,
            )))
        })()),
        "tools_format_args_brief" => Some((|| {
            let fn_name = req_str(payload, "fn_name")?;
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let max_len = opt_usize(payload, "max_len", 200);
            let attachments = map_strings(payload, "attachment_names");
            Ok(
                tools_display::format_tool_args_brief(fn_name, fn_args, max_len, &attachments)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        })()),

        // ── ignore_coverage (tree_index_coverage.py) ─────────────────────
        "cov_compile_rules" => Some((|| {
            let data = ignore_coverage::decode_b64_bytes(req_str(payload, "data_b64")?)?;
            let strip = opt_usize(payload, "strip", 0);
            let fold = opt_bool(payload, "fold", false);
            let rules = ignore_coverage::RuleList::compile(&data, strip, fold);
            let (handle, count) = state.rule_store.insert(rules);
            Ok(json!({"handle": handle, "count": count}))
        })()),
        "cov_verdict" => Some((|| {
            let handles: Vec<u64> = payload
                .get("handles")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            let rel_b = ignore_coverage::decode_b64_bytes(req_str(payload, "rel_b64")?)?;
            let name_b = ignore_coverage::decode_b64_bytes(req_str(payload, "name_b64")?)?;
            let is_dir = opt_bool(payload, "is_dir", false);
            let v = state
                .rule_store
                .verdict_chain(&handles, &rel_b, &name_b, is_dir)?;
            Ok(match v {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            })
        })()),
        "cov_eval_dir_batch" => Some((|| {
            let gi_handles: Vec<u64> = payload
                .get("gitignore_handles")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            let di_handles: Vec<u64> = payload
                .get("dot_ignore_handles")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            let ignore_dirs: HashSet<String> =
                vec_strings(payload, "ignore_dirs").into_iter().collect();
            let tracked_only = opt_bool(payload, "tracked_only", false);
            let raw_items = payload
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut items = Vec::with_capacity(raw_items.len());
            for row in raw_items {
                if let Some(arr) = row.as_array() {
                    if arr.len() >= 3 {
                        let rel_b =
                            ignore_coverage::decode_b64_bytes(arr[0].as_str().unwrap_or(""))?;
                        let name_b =
                            ignore_coverage::decode_b64_bytes(arr[1].as_str().unwrap_or(""))?;
                        let is_dir = arr[2].as_bool().unwrap_or(false);
                        items.push((rel_b, name_b, is_dir));
                    }
                }
            }
            let res = state.rule_store.eval_dir_batch(
                &gi_handles,
                &di_handles,
                &ignore_dirs,
                tracked_only,
                &items,
            )?;
            Ok(Value::Array(
                res.into_iter()
                    .map(|(dot, pruned)| json!([dot, pruned]))
                    .collect(),
            ))
        })()),
        "cov_git_bool" => Some((|| {
            let raw = ignore_coverage::decode_b64_bytes(req_str(payload, "value_b64")?)?;
            Ok(Value::Bool(ignore_coverage::git_bool(&raw)))
        })()),

        // ── journal_core (journal.py) ────────────────────────────────────
        "journal_split_entries" => Some((|| {
            let text = req_str(payload, "text")?;
            let (header, entries) = journal_core::split_entries(text);
            Ok(json!([header, entries]))
        })()),
        "journal_partition_by_budget" => Some((|| {
            let entries = vec_strings(payload, "entries");
            let max_bytes = opt_usize(payload, "max_bytes", 24_000);
            let (recent, older) = journal_core::partition_by_budget(&entries, max_bytes);
            Ok(json!([recent, older]))
        })()),
        "journal_entry_title" => Some((|| {
            let entry = req_str(payload, "entry")?;
            Ok(Value::String(journal_core::entry_title(entry)))
        })()),
        "journal_month_of" => Some((|| {
            let entry = req_str(payload, "entry")?;
            Ok(Value::String(journal_core::month_of(entry)))
        })()),
        "journal_build_injection" => Some((|| {
            let text = req_str(payload, "text")?;
            let recent_bytes = opt_usize(payload, "recent_bytes", 24_000);
            let index_max = opt_usize(payload, "index_max", 80);
            Ok(Value::String(journal_core::build_injection(
                text,
                recent_bytes,
                index_max,
            )))
        })()),
        "journal_plan_rotation" => Some((|| {
            let text = req_str(payload, "text")?;
            let threshold = opt_usize(payload, "threshold", 512 * 1024);
            let keep_bytes = opt_usize(payload, "keep_bytes", 200 * 1024);
            Ok(journal_core::plan_rotation(text, threshold, keep_bytes).unwrap_or(Value::Null))
        })()),

        // ── toolchains_core (toolchains.py) ──────────────────────────────
        "tc_is_temporary" => Some((|| {
            let path = req_str(payload, "path")?;
            let tmp_roots = vec_strings(payload, "tmp_roots");
            Ok(Value::Bool(toolchains_core::is_temporary_location(
                path, &tmp_roots,
            )))
        })()),
        "tc_parse_registry" => Some((|| {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let source = opt_str(payload, "source").unwrap_or(toolchains_core::REGISTRY_FILENAME);
            let tmp_roots = vec_strings(payload, "tmp_roots");
            toolchains_core::parse_registry(doc, source, &tmp_roots)
        })()),
        "tc_load_registry" => Some((|| {
            let root = opt_str(payload, "root");
            let tmp_roots = vec_strings(payload, "tmp_roots");
            Ok(toolchains_core::load_registry(root, &tmp_roots)?.unwrap_or(Value::Null))
        })()),
        "tc_apply" => {
            Some((|| {
                let existing_path = opt_str(payload, "existing_path");
                let defpath = opt_str(payload, "defpath").unwrap_or("/bin:/usr/bin");
                let root = opt_str(payload, "root");
                let tmp_roots = vec_strings(payload, "tmp_roots");
                Ok(toolchains_core::apply_project_toolchains(
                    existing_path,
                    defpath,
                    root,
                    &tmp_roots,
                )?
                .unwrap_or(Value::Null))
            })())
        }
        "tc_missing_notices" => Some((|| {
            let missing_names = opt_str(payload, "missing_names");
            let exit_code = opt_i64(payload, "exit_code", 0);
            Ok(json!(toolchains_core::missing_toolchain_notices(
                missing_names,
                exit_code
            )))
        })()),
        "tc_status" => Some((|| {
            let root = req_str(payload, "root")?;
            let tmp_roots = vec_strings(payload, "tmp_roots");
            Ok(Value::Array(toolchains_core::status(root, &tmp_roots)?))
        })()),

        // ── shell_find_core (shell_find.py) ──────────────────────────────
        "shell_find_walk" => Some((|| {
            let base = req_str(payload, "base")?;
            let root = req_str(payload, "root")?;
            let patterns = vec_strings(payload, "patterns");
            let case_sensitive = opt_bool(payload, "case_sensitive", true);
            let entry_type = opt_str(payload, "entry_type").unwrap_or("any");
            let max_depth = payload
                .get("max_depth")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let min_depth = opt_usize(payload, "min_depth", 0);
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let scan_budget = opt_usize(payload, "scan_budget", 250_000);
            let deadline_s = opt_i64(payload, "deadline_s", 30).max(1) as u64;
            Ok(shell_find_core::shell_find(
                base,
                root,
                &patterns,
                case_sensitive,
                entry_type,
                max_depth,
                min_depth,
                limit,
                scan_budget,
                deadline_s,
            )
            .unwrap_or(Value::Null))
        })()),

        // ── context_core (indexer.py + instructions.py) ──────────────────
        "ctx_within_git_tree" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(Value::Bool(context_core::within_git_tree(path)))
        })()),
        "ctx_gitignore_has_entry" => Some((|| {
            let lines: HashSet<String> =
                vec_strings(payload, "existing_lines").into_iter().collect();
            let entry = req_str(payload, "entry")?;
            Ok(Value::Bool(context_core::gitignore_has_entry(
                &lines, entry,
            )))
        })()),
        "ctx_ensure_gitignored" => Some((|| {
            let root = req_str(payload, "root")?;
            let entries = vec_strings(payload, "entries");
            let header = req_str(payload, "header")?;
            Ok(
                match context_core::ensure_gitignored(root, &entries, header) {
                    Some(added) => json!(added),
                    None => Value::Null,
                },
            )
        })()),
        "ctx_build_prompt" => Some((|| {
            let path = req_str(payload, "path")?;
            let primary_name = req_str(payload, "primary_name")?;
            let primary_is_ro = opt_bool(payload, "primary_is_ro", false);
            let extra_roots: Vec<(String, String, bool)> = payload
                .get("extra_roots")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|row| {
                            let a = row.as_array()?;
                            Some((
                                a.first()?.as_str()?.to_owned(),
                                a.get(1)?.as_str()?.to_owned(),
                                a.get(2)?.as_bool().unwrap_or(false),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let latency_class = opt_str(payload, "latency_class");
            let timeout_multiplier = payload.get("timeout_multiplier").and_then(Value::as_f64);
            let rendered_guidance = opt_str(payload, "rendered_guidance").unwrap_or("");
            let journal_file = opt_str(payload, "journal_file").unwrap_or("JOURNAL.md");
            Ok(Value::String(context_core::build_context_prompt(
                path,
                primary_name,
                primary_is_ro,
                &extra_roots,
                latency_class,
                timeout_multiplier,
                rendered_guidance,
                journal_file,
            )))
        })()),
        "instr_skipped_row" => Some((|| {
            let path = req_str(payload, "path")?;
            let root = req_str(payload, "root")?;
            let scope = req_str(payload, "scope")?;
            let kind = req_str(payload, "kind")?;
            let reason = req_str(payload, "reason")?;
            Ok(context_core::skipped_rule_row(
                path, root, scope, kind, reason,
            ))
        })()),
        "instr_check_bounds" => Some((|| {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            context_core::check_guidance_bounds(&rows)?;
            Ok(Value::Bool(true))
        })()),
        "instr_skip_notice" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(Value::String(context_core::skip_notice(row)))
        })()),
        "instr_render_rule" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(Value::String(context_core::render_rule(row)))
        })()),
        "instr_render_guidance" => Some((|| {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let (text, warnings) = context_core::render_guidance(&rows)?;
            Ok(json!({"text": text, "warnings": warnings}))
        })()),

        // ── workspace_meta (binding, worktree_registry, discovery, vi, receipts, acceptance, residue) ──
        "wb_common_dir" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let home = opt_str(payload, "home");
            Ok(workspace_meta::binding_common_dir(canonical, home)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "wb_record_path" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let conv = opt_str(payload, "conversation").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(workspace_meta::binding_record_path(canonical, conv, home)
                .map(Value::String)
                .unwrap_or(Value::Null))
        })()),
        "wb_read" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let conv = opt_str(payload, "conversation").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(workspace_meta::binding_read(canonical, conv, home).unwrap_or(Value::Null))
        })()),
        "wb_write" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let conv = opt_str(payload, "conversation").unwrap_or("");
            let root = req_str(payload, "root")?;
            let branch = opt_str(payload, "branch").unwrap_or("");
            let user_id = opt_i64(payload, "user_id", 0);
            let now_s = opt_i64(payload, "now_s", 0);
            let home = opt_str(payload, "home");
            Ok(Value::String(workspace_meta::binding_write(
                canonical, conv, root, branch, user_id, now_s, home,
            )?))
        })()),
        "wb_clear" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let conv = opt_str(payload, "conversation").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(Value::Bool(workspace_meta::binding_clear(
                canonical, conv, home,
            )))
        })()),
        "wb_for_root" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let root = req_str(payload, "root")?;
            let home = opt_str(payload, "home");
            Ok(workspace_meta::binding_for_root(canonical, root, home).unwrap_or(Value::Null))
        })()),
        "wb_bound_roots" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let excluding = opt_str(payload, "excluding").unwrap_or("");
            let home = opt_str(payload, "home");
            Ok(json!(workspace_meta::binding_bound_roots(
                canonical, excluding, home
            )))
        })()),
        "wb_clear_path" => Some((|| {
            let canonical = req_str(payload, "canonical")?;
            let root = req_str(payload, "root")?;
            let home = opt_str(payload, "home");
            Ok(json!(workspace_meta::binding_clear_path_bindings(
                canonical, root, home
            )))
        })()),
        "wt_main_worktree" => Some((|| {
            let common_dir = req_str(payload, "common_dir")?;
            Ok(Value::String(workspace_meta::wt_main_worktree(common_dir)))
        })()),
        "wt_has_main_checkout" => Some((|| {
            let common_dir = req_str(payload, "common_dir")?;
            Ok(Value::Bool(workspace_meta::wt_has_main_checkout(
                common_dir,
            )))
        })()),
        "wt_registered_worktrees" => Some((|| {
            let common_dir = req_str(payload, "common_dir")?;
            Ok(json!(workspace_meta::wt_registered_worktrees(common_dir)?))
        })()),
        "wt_is_registered" => Some((|| {
            let common_dir = req_str(payload, "common_dir")?;
            let path = req_str(payload, "path")?;
            Ok(Value::Bool(workspace_meta::wt_is_registered(
                common_dir, path,
            )?))
        })()),
        "wt_worktree_with_branch" => Some((|| {
            let common_dir = req_str(payload, "common_dir")?;
            let branch_ref = req_str(payload, "ref")?;
            Ok(
                workspace_meta::wt_worktree_with_branch(common_dir, branch_ref)?
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        })()),
        "disc_valid_record" => Some((|| {
            let rec = payload.get("record").unwrap_or(&Value::Null);
            Ok(Value::Bool(workspace_meta::disc_valid_record(rec)))
        })()),
        "disc_journal_load" => Some((|| {
            let path = req_str(payload, "path")?;
            let header = payload.get("header").unwrap_or(&Value::Null);
            workspace_meta::disc_journal_load(path, header)
        })()),
        "disc_summarize" => Some((|| {
            let order = vec_strings(payload, "order");
            let records = payload
                .get("records")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(workspace_meta::disc_summarize(&order, &records))
        })()),
        "disc_project_shares" => Some((|| {
            let folders: Vec<(String, usize)> = payload
                .get("project_folders")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|row| {
                            let a = row.as_array()?;
                            Some((
                                a.first()?.as_str()?.to_owned(),
                                a.get(1)?.as_u64()? as usize,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let projects = vec_strings(payload, "projects");
            Ok(Value::Object(workspace_meta::disc_project_shares(
                &folders, &projects,
            )))
        })()),
        "vi_is_test_root_path" => Some((|| {
            let path = req_str(payload, "path")?;
            Ok(Value::Bool(workspace_meta::vi_is_test_root_path(path)))
        })()),
        "vi_select_paths" => Some((|| {
            let inv = vec_strings(payload, "inventory");
            let paths = vec_strings(payload, "paths");
            Ok(json!(workspace_meta::vi_select_paths(&inv, &paths)?))
        })()),
        "vi_parse_ls_tree" => Some((|| {
            let stdout_b64 = req_str(payload, "stdout_b64")?;
            Ok(Value::Object(workspace_meta::vi_parse_ls_tree_inventory(
                stdout_b64,
            )?))
        })()),
        "vi_parse_cat_file_batch" => Some((|| {
            let blobs = vec_strings(payload, "blobs");
            let output_b64 = req_str(payload, "output_b64")?;
            Ok(Value::Object(workspace_meta::vi_parse_cat_file_batch(
                &blobs, output_b64,
            )?))
        })()),
        "vi_checksum" => Some((|| {
            let entries = payload.get("entries").unwrap_or(&Value::Null);
            Ok(Value::String(workspace_meta::vi_checksum(entries)))
        })()),
        "vi_read_cache" => Some((|| {
            let path = req_str(payload, "path")?;
            let extractor = req_str(payload, "extractor")?;
            Ok(Value::Object(workspace_meta::vi_read_cache(
                path, extractor,
            )))
        })()),
        "vi_publish_cache" => Some((|| {
            let path = req_str(payload, "path")?;
            let data = payload.get("payload").unwrap_or(&Value::Null);
            Ok(Value::String(workspace_meta::vi_publish_cache(path, data)))
        })()),
        "receipt_relative_path" => Some((|| {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(workspace_meta::receipt_relative_path(value)?))
        })()),
        "receipt_decode_write" => Some((|| {
            let result = payload.get("result").unwrap_or(&Value::Null);
            let requested = payload
                .get("requested_paths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let max_files = opt_usize(payload, "max_files_per_command", 30);
            Ok(Value::Array(workspace_meta::receipt_decode_write(
                result, &requested, max_files,
            )?))
        })()),
        "receipt_file_change_identity" => Some((|| {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(Value::Array(workspace_meta::receipt_file_change_identity(
                entry,
            )))
        })()),
        "receipt_is_host_file_change" => Some((|| {
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            Ok(Value::Bool(workspace_meta::receipt_is_host_file_change(
                entry,
            )))
        })()),
        "receipt_merge_file_changes" => Some((|| {
            let groups: Vec<Vec<Value>> = payload
                .get("groups")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|g| g.as_array().cloned().unwrap_or_default())
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(workspace_meta::receipt_merge_file_changes(
                &groups,
            )))
        })()),
        "da_command_digest" => Some((|| {
            let cmd = req_str(payload, "command")?;
            Ok(Value::String(workspace_meta::da_command_digest(cmd)))
        })()),
        "da_valid_record" => Some((|| {
            let rec = payload.get("record").unwrap_or(&Value::Null);
            Ok(Value::Bool(workspace_meta::da_valid_record(rec)))
        })()),
        "da_gate_record" => Some((|| {
            let base = req_str(payload, "base")?;
            let target = req_str(payload, "target")?;
            let tree = req_str(payload, "tree")?;
            let command = opt_str(payload, "command").unwrap_or("");
            let passed = opt_bool(payload, "passed", false);
            let observed_at = payload.get("observed_at").unwrap_or(&Value::Null);
            let builtin = opt_str(payload, "builtin").unwrap_or("unknown");
            let proj_cmd = opt_str(payload, "project_command").unwrap_or("not_run");
            workspace_meta::da_gate_record(
                base,
                target,
                tree,
                command,
                passed,
                observed_at,
                builtin,
                proj_cmd,
            )
        })()),
        "da_project_acceptance" => Some((|| {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let current_command = opt_str(payload, "current_command");
            Ok(workspace_meta::da_project_acceptance(row, current_command))
        })()),
        "sr_parse_head_entry" => Some((|| {
            let stdout = req_str(payload, "stdout")?;
            let path = req_str(payload, "path")?;
            Ok(workspace_meta::sr_parse_head_entry(stdout, path).unwrap_or(Value::Null))
        })()),
        "sr_is_staged" => Some((|| {
            let stdout = req_str(payload, "stdout")?;
            let path = req_str(payload, "path")?;
            let head_entry = payload.get("head_entry").filter(|v| !v.is_null());
            Ok(Value::Bool(workspace_meta::sr_is_staged(
                stdout, path, head_entry,
            )))
        })()),
        "sr_match_superseded" => Some((|| {
            let revisions = vec_strings(payload, "revisions");
            let stdout = req_str(payload, "stdout")?;
            let oid = req_str(payload, "oid")?;
            Ok(workspace_meta::sr_match_superseded(&revisions, stdout, oid).unwrap_or(Value::Null))
        })()),

        _ => crate::rpc_part2_ext::dispatch_op_part2_ext(op, payload),
    }
}

//! Cluster 7: `app`, `presence`, `cross_dc`, `server_boot`, `resource_control`, `desktop_wire`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use indexmap::IndexMap;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{TailError, TailResult};
use crate::pycompat::{
    as_f64_loose, as_i64_loose, chars_prefix, get_bool, get_str, opt_arr, opt_bool, opt_f64,
    opt_i64, opt_obj, opt_str, py_eq, py_json_dumps, py_round, py_round_i64, py_str, py_str_repr,
    py_strip, py_truthy, req_str, strict_int,
};

#[derive(Default)]
pub struct State {}

pub const OP_NAMES: &[&str] = &[
    // app
    "app.plugin_plan",
    "app.plugin_format_log",
    "app.lifecycle_init_state",
    "app.lifecycle_register_handler",
    "app.lifecycle_transition",
    "app.asgi_classify_outcomes",
    "app.permission_error_descriptor",
    "app.assembly_validate",
    "app.assembly_descriptor",
    // presence
    "presence.validate_owner_id",
    "presence.peer_key",
    "presence.peer_label",
    "presence.compute_status",
    "presence.status_label",
    "presence.decorate",
    "presence.bounded_sweep_interval",
    "presence.detect_overlaps",
    "presence.announce",
    "presence.heartbeat",
    "presence.record_files",
    "presence.mark_idle",
    "presence.snapshot_peers",
    "presence.sweep",
    // cross_dc
    "cross_dc.apply_config",
    "cross_dc.parse_cluster_mounts",
    "cross_dc.build_path_index",
    "cross_dc.evaluate_benchmark",
    "cross_dc.match_cluster",
    "cross_dc.classify_path",
    "cross_dc.format_status",
    // server_boot
    "server_boot.loopback_host",
    "server_boot.check_network_bind",
    "server_boot.parse_lock_entry",
    "server_boot.classify_cmdline",
    "server_boot.format_heartbeat",
    "server_boot.parse_heartbeat",
    "server_boot.heartbeat_thresholds",
    "server_boot.eval_wedge_age",
    "server_boot.validate_serve_mode",
    "server_boot.decide_reclaim",
    "server_boot.plan_host_era_retirement",
    "server_boot.format_lock_stamp",
    "server_boot.format_project_owned_msg",
    "server_boot.decide_project_ownership",
    // resource_control
    "resource_control.validate_owner",
    "resource_control.normalize_sample",
    "resource_control.merge_root_sample",
    "resource_control.root_resize_plan",
    "resource_control.swarm_sample",
    "resource_control.frames_sample",
    "resource_control.launch_policy_doc",
    "resource_control.diff_snapshot_changes",
    "resource_control.controller_init",
    "resource_control.controller_bind",
    "resource_control.controller_apply_samples",
    "resource_control.controller_snapshot",
    "resource_control.controller_capacity",
    "resource_control.controller_plan",
    "resource_control.controller_begin_apply",
    "resource_control.controller_apply_step",
    "resource_control.controller_tick",
    "resource_control.controller_close",
    // desktop_wire
    "desktop_wire.bridge_policy",
    "desktop_wire.resolve_process_agent_token",
    "desktop_wire.tier_info",
    "desktop_wire.http_base",
    "desktop_wire.build_pairing_link",
    "desktop_wire.parse_pairing_link",
    "desktop_wire.fingerprint",
    "desktop_wire.headless_join_command",
    "desktop_wire.parse_join_input",
    "desktop_wire.attachment_id",
    "desktop_wire.migrate_attachments",
    "desktop_wire.node_binary_names",
    "desktop_wire.build_node_command",
];

pub fn dispatch(_state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    match op {
        // app
        "app.plugin_plan" => Some(op_app_plugin_plan(payload)),
        "app.plugin_format_log" => Some(op_app_plugin_format_log(payload)),
        "app.lifecycle_init_state" => Some(op_app_lifecycle_init_state()),
        "app.lifecycle_register_handler" => Some(op_app_lifecycle_register_handler(payload)),
        "app.lifecycle_transition" => Some(op_app_lifecycle_transition(payload)),
        "app.asgi_classify_outcomes" => Some(op_app_asgi_classify_outcomes(payload)),
        "app.permission_error_descriptor" => Some(op_app_permission_error_descriptor(payload)),
        "app.assembly_validate" => Some(op_app_assembly_validate(payload)),
        "app.assembly_descriptor" => Some(op_app_assembly_descriptor(payload)),
        // presence
        "presence.validate_owner_id" => Some(op_presence_validate_owner_id(payload)),
        "presence.peer_key" => Some(op_presence_peer_key(payload)),
        "presence.peer_label" => Some(op_presence_peer_label(payload)),
        "presence.compute_status" => Some(op_presence_compute_status(payload)),
        "presence.status_label" => Some(op_presence_status_label(payload)),
        "presence.decorate" => Some(op_presence_decorate(payload)),
        "presence.bounded_sweep_interval" => Some(op_presence_bounded_sweep_interval(payload)),
        "presence.detect_overlaps" => Some(op_presence_detect_overlaps(payload)),
        "presence.announce" => Some(op_presence_announce(payload)),
        "presence.heartbeat" => Some(op_presence_heartbeat(payload)),
        "presence.record_files" => Some(op_presence_record_files(payload)),
        "presence.mark_idle" => Some(op_presence_mark_idle(payload)),
        "presence.snapshot_peers" => Some(op_presence_snapshot_peers(payload)),
        "presence.sweep" => Some(op_presence_sweep(payload)),
        // cross_dc
        "cross_dc.apply_config" => Some(op_cross_dc_apply_config(payload)),
        "cross_dc.parse_cluster_mounts" => Some(op_cross_dc_parse_cluster_mounts(payload)),
        "cross_dc.build_path_index" => Some(op_cross_dc_build_path_index(payload)),
        "cross_dc.evaluate_benchmark" => Some(op_cross_dc_evaluate_benchmark(payload)),
        "cross_dc.match_cluster" => Some(op_cross_dc_match_cluster(payload)),
        "cross_dc.classify_path" => Some(op_cross_dc_classify_path(payload)),
        "cross_dc.format_status" => Some(op_cross_dc_format_status(payload)),
        // server_boot
        "server_boot.loopback_host" => Some(op_server_boot_loopback_host(payload)),
        "server_boot.check_network_bind" => Some(op_server_boot_check_network_bind(payload)),
        "server_boot.parse_lock_entry" => Some(op_server_boot_parse_lock_entry(payload)),
        "server_boot.classify_cmdline" => Some(op_server_boot_classify_cmdline(payload)),
        "server_boot.format_heartbeat" => Some(op_server_boot_format_heartbeat(payload)),
        "server_boot.parse_heartbeat" => Some(op_server_boot_parse_heartbeat(payload)),
        "server_boot.heartbeat_thresholds" => Some(op_server_boot_heartbeat_thresholds(payload)),
        "server_boot.eval_wedge_age" => Some(op_server_boot_eval_wedge_age(payload)),
        "server_boot.validate_serve_mode" => Some(op_server_boot_validate_serve_mode(payload)),
        "server_boot.decide_reclaim" => Some(op_server_boot_decide_reclaim(payload)),
        "server_boot.plan_host_era_retirement" => {
            Some(op_server_boot_plan_host_era_retirement(payload))
        }
        "server_boot.format_lock_stamp" => Some(op_server_boot_format_lock_stamp(payload)),
        "server_boot.format_project_owned_msg" => {
            Some(op_server_boot_format_project_owned_msg(payload))
        }
        "server_boot.decide_project_ownership" => {
            Some(op_server_boot_decide_project_ownership(payload))
        }
        // resource_control
        "resource_control.validate_owner" => Some(op_rc_validate_owner(payload)),
        "resource_control.normalize_sample" => Some(op_rc_normalize_sample(payload)),
        "resource_control.merge_root_sample" => Some(op_rc_merge_root_sample(payload)),
        "resource_control.root_resize_plan" => Some(op_rc_root_resize_plan(payload)),
        "resource_control.swarm_sample" => Some(op_rc_swarm_sample(payload)),
        "resource_control.frames_sample" => Some(op_rc_frames_sample(payload)),
        "resource_control.launch_policy_doc" => Some(op_rc_launch_policy_doc(payload)),
        "resource_control.diff_snapshot_changes" => Some(op_rc_diff_snapshot_changes(payload)),
        "resource_control.controller_init" => Some(op_rc_controller_init(payload)),
        "resource_control.controller_bind" => Some(op_rc_controller_bind(payload)),
        "resource_control.controller_apply_samples" => {
            Some(op_rc_controller_apply_samples(payload))
        }
        "resource_control.controller_snapshot" => Some(op_rc_controller_snapshot(payload)),
        "resource_control.controller_capacity" => Some(op_rc_controller_capacity(payload)),
        "resource_control.controller_plan" => Some(op_rc_controller_plan(payload)),
        "resource_control.controller_begin_apply" => Some(op_rc_controller_begin_apply(payload)),
        "resource_control.controller_apply_step" => Some(op_rc_controller_apply_step(payload)),
        "resource_control.controller_tick" => Some(op_rc_controller_tick(payload)),
        "resource_control.controller_close" => Some(op_rc_controller_close(payload)),
        // desktop_wire
        "desktop_wire.bridge_policy" => Some(op_dw_bridge_policy(payload)),
        "desktop_wire.resolve_process_agent_token" => {
            Some(op_dw_resolve_process_agent_token(payload))
        }
        "desktop_wire.tier_info" => Some(op_dw_tier_info(payload)),
        "desktop_wire.http_base" => Some(op_dw_http_base(payload)),
        "desktop_wire.build_pairing_link" => Some(op_dw_build_pairing_link(payload)),
        "desktop_wire.parse_pairing_link" => Some(op_dw_parse_pairing_link(payload)),
        "desktop_wire.fingerprint" => Some(op_dw_fingerprint(payload)),
        "desktop_wire.headless_join_command" => Some(op_dw_headless_join_command(payload)),
        "desktop_wire.parse_join_input" => Some(op_dw_parse_join_input(payload)),
        "desktop_wire.attachment_id" => Some(op_dw_attachment_id(payload)),
        "desktop_wire.migrate_attachments" => Some(op_dw_migrate_attachments(payload)),
        "desktop_wire.node_binary_names" => Some(op_dw_node_binary_names(payload)),
        "desktop_wire.build_node_command" => Some(op_dw_build_node_command(payload)),
        _ => None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 1: app
// ═══════════════════════════════════════════════════════════════════════════

fn op_app_plugin_plan(payload: &Value) -> TailResult<Value> {
    let kind = req_str(payload, "kind")?;
    let group = match kind {
        "blueprints" => "tofu.blueprints",
        "startup" => "tofu.startup",
        "shutdown" => "tofu.shutdown",
        "task_runtimes" => "tofu.task_runtimes",
        other => return Err(TailError::value(format!("unknown plugin kind: {other}"))),
    };
    Ok(json!({ "group": group }))
}

fn op_app_plugin_format_log(payload: &Value) -> TailResult<Value> {
    let kind = req_str(payload, "kind")?;
    let group = get_str(payload, "group");
    let name = opt_str(payload, "name")
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let name_repr = py_str_repr(name);
    let ok = get_bool(payload, "ok", true);
    let error = get_str(payload, "error");
    let count = opt_i64(payload, "count").unwrap_or(0);

    let (level, message) = if ok {
        let msg = match kind {
            "blueprints" => {
                format!("[PluginRegistry] loaded {count} blueprint(s) from {name_repr}")
            }
            "hook" => format!("[PluginRegistry] ran {group} hook from {name_repr}"),
            "task_runtimes" => {
                format!("[PluginRegistry] loaded task runtime(s) from {name_repr}")
            }
            other => return Err(TailError::value(format!("unknown log kind: {other}"))),
        };
        ("info", msg)
    } else {
        let msg = match kind {
            "blueprints" => {
                format!("[PluginRegistry] blueprint plugin {name_repr} failed: {error}")
            }
            "hook" => format!("[PluginRegistry] {group} hook {name_repr} failed: {error}"),
            "task_runtimes" => {
                format!("[PluginRegistry] task-runtime plugin {name_repr} failed: {error}")
            }
            other => return Err(TailError::value(format!("unknown log kind: {other}"))),
        };
        ("warning", msg)
    };
    Ok(json!({ "level": level, "message": message }))
}

fn op_app_lifecycle_init_state() -> TailResult<Value> {
    Ok(json!({
        "status": "created",
        "started_at": Value::Null,
        "stopped_at": Value::Null,
        "current_handler": Value::Null,
        "startup_handlers": [],
        "shutdown_handlers": [],
        "startup_completed": [],
        "shutdown_completed": [],
        "shutdown_errors": [],
        "shutdown_ran": false,
    }))
}

fn op_app_lifecycle_register_handler(payload: &Value) -> TailResult<Value> {
    let existing: Vec<String> = opt_arr(payload, "existing")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let explicit = opt_str(payload, "name").filter(|s| !s.is_empty());
    let resolved_name = if let Some(n) = explicit {
        n.to_owned()
    } else {
        let module = get_str(payload, "module");
        let qualname = opt_str(payload, "qualname")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| get_str(payload, "repr"));
        format!("{module}.{qualname}")
            .trim_start_matches('.')
            .to_owned()
    };
    if existing.iter().any(|n| n == &resolved_name) {
        return Ok(json!({
            "added": false,
            "resolved_name": resolved_name,
            "names": existing,
        }));
    }
    let mut names = existing;
    names.push(resolved_name.clone());
    Ok(json!({
        "added": true,
        "resolved_name": resolved_name,
        "names": names,
    }))
}

fn op_app_lifecycle_transition(payload: &Value) -> TailResult<Value> {
    let action = req_str(payload, "action")?;
    let state = opt_obj(payload, "state").cloned().unwrap_or_default();
    match action {
        "startup_begin" => {
            let status = state.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "serving" {
                return Ok(json!({ "skip": true, "patch": {} }));
            }
            let now = opt_f64(payload, "now").unwrap_or(0.0);
            Ok(json!({
                "skip": false,
                "patch": {
                    "status": "starting",
                    "started_at": now,
                    "stopped_at": Value::Null,
                    "current_handler": Value::Null,
                    "startup_completed": [],
                    "shutdown_ran": false,
                    "shutdown_completed": [],
                    "shutdown_errors": [],
                }
            }))
        }
        "startup_step_ok" => {
            let name = req_str(payload, "name")?;
            let mut completed: Vec<Value> = state
                .get("startup_completed")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            completed.push(Value::String(name.to_owned()));
            Ok(json!({ "patch": { "startup_completed": completed } }))
        }
        "startup_finish" => Ok(json!({
            "patch": { "status": "serving", "current_handler": Value::Null }
        })),
        "startup_fail" => Ok(json!({
            "patch": { "status": "startup_failed", "current_handler": Value::Null }
        })),
        "shutdown_begin" => {
            let ran = state
                .get("shutdown_ran")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if ran {
                return Ok(json!({ "skip": true, "order": [], "patch": {} }));
            }
            let count = opt_i64(payload, "handler_count").unwrap_or(0).max(0) as usize;
            let order: Vec<usize> = (0..count).rev().collect();
            Ok(json!({
                "skip": false,
                "order": order,
                "patch": {
                    "shutdown_ran": true,
                    "status": "stopping",
                }
            }))
        }
        "shutdown_step_ok" => {
            let name = req_str(payload, "name")?;
            let mut completed: Vec<Value> = state
                .get("shutdown_completed")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            completed.push(Value::String(name.to_owned()));
            Ok(json!({ "patch": { "shutdown_completed": completed } }))
        }
        "shutdown_step_fail" => {
            let name = req_str(payload, "name")?;
            let err_repr = get_str(payload, "error_repr");
            let mut errors: Vec<Value> = state
                .get("shutdown_errors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            errors.push(json!([name, err_repr]));
            Ok(json!({ "patch": { "shutdown_errors": errors } }))
        }
        "shutdown_finish" => {
            let final_status = req_str(payload, "final_status")?;
            let now = opt_f64(payload, "now").unwrap_or(0.0);
            Ok(json!({
                "patch": {
                    "status": final_status,
                    "stopped_at": now,
                    "current_handler": Value::Null,
                }
            }))
        }
        other => Err(TailError::value(format!(
            "unknown lifecycle transition: {other}"
        ))),
    }
}

fn op_app_asgi_classify_outcomes(payload: &Value) -> TailResult<Value> {
    let outcomes = opt_arr(payload, "outcomes").unwrap_or(&[]);
    let cleanup = get_bool(payload, "cleanup", false);
    let mut debug_count: usize = 0;
    let mut error_indices: Vec<usize> = Vec::new();
    let mut reraise_index: Option<usize> = None;

    for (idx, item) in outcomes.iter().enumerate() {
        match item.as_str().unwrap_or("ok") {
            "peer_disconnected" => debug_count += 1,
            "error" => {
                if cleanup {
                    error_indices.push(idx);
                } else if reraise_index.is_none() {
                    reraise_index = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(json!({
        "debug_count": debug_count,
        "error_indices": error_indices,
        "reraise_index": reraise_index,
    }))
}

fn op_app_permission_error_descriptor(payload: &Value) -> TailResult<Value> {
    let path = get_str(payload, "path");
    let detail_raw = get_str(payload, "detail");
    let is_v4 = get_bool(payload, "is_v4", false);
    if is_v4 {
        let detail = if detail_raw.is_empty() {
            "This principal cannot access the resource."
        } else {
            detail_raw
        };
        Ok(json!({
            "kind": "v4",
            "status": 403,
            "code": "permission_denied",
            "title": "Permission denied",
            "detail": detail,
            "instance": path,
        }))
    } else {
        Ok(json!({
            "kind": "v1",
            "error_type": "permission",
            "status": 403,
            "message": detail_raw,
        }))
    }
}

fn op_app_assembly_validate(payload: &Value) -> TailResult<Value> {
    let token_count_is_bool = get_bool(payload, "native_token_count_is_bool", false);
    let token_count = get_bool(payload, "native_token_count", false);
    let has_image = get_bool(payload, "has_native_image", false);
    if !token_count_is_bool || (token_count && !has_image) {
        return Err(TailError::value(
            "native token count requires explicit image and boolean selection",
        ));
    }
    let has_html = get_bool(payload, "has_native_html_factory", false);
    let html_callable = get_bool(payload, "native_html_factory_callable", false);
    if has_html && !html_callable {
        return Err(TailError::type_err(
            "application HTML binding factory must be callable",
        ));
    }
    let has_root = get_bool(payload, "has_native_root", false);
    let root_valid = get_bool(payload, "native_root_valid", false);
    if has_root && (!root_valid || !has_image) {
        return Err(TailError::value(
            "native ROOT requires explicit application configuration and image",
        ));
    }
    let already = get_bool(payload, "already_assembled", false);
    if already {
        if has_html && !get_bool(payload, "html_factory_matches", false) {
            return Err(TailError::value(
                "assembled application HTML binding factory differs",
            ));
        }
        if has_image && !get_bool(payload, "native_image_matches", false) {
            return Err(TailError::value(
                "assembled application native image differs",
            ));
        }
        if has_root && !get_bool(payload, "native_root_matches", false) {
            return Err(TailError::value(
                "assembled application native ROOT differs",
            ));
        }
        return Ok(json!({ "already_assembled": true, "discover_plugins": false }));
    }
    let raw_env = py_strip(get_str(payload, "discover_plugins_env")).to_ascii_lowercase();
    let discover_plugins = matches!(raw_env.as_str(), "1" | "true" | "yes" | "on");
    Ok(json!({
        "already_assembled": false,
        "discover_plugins": discover_plugins,
    }))
}

fn op_app_assembly_descriptor(payload: &Value) -> TailResult<Value> {
    let static_dir = get_str(payload, "static_dir");
    let mut blueprints: Vec<String> = opt_arr(payload, "blueprints")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    blueprints.sort();
    Ok(json!({
        "static_dir": static_dir,
        "blueprints": blueprints,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 2: presence
// ═══════════════════════════════════════════════════════════════════════════

const PRESENCE_ACTIVE_TTL_SEC: f64 = 25.0;
const PRESENCE_IDLE_TTL_SEC: f64 = 180.0;

fn validate_owner_id_val(val: Option<&Value>) -> TailResult<i64> {
    let err = || TailError::value("presence user_id must be a positive integer");
    let v = val.ok_or_else(err)?;
    let owner = match v {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => return Err(err()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(err());
                }
                f.trunc() as i64
            } else {
                return Err(err());
            }
        }
        Value::String(s) => py_strip(s).parse::<i64>().map_err(|_| err())?,
    };
    if owner < 1 {
        return Err(err());
    }
    Ok(owner)
}

fn op_presence_validate_owner_id(payload: &Value) -> TailResult<Value> {
    let owner = validate_owner_id_val(payload.get("user_id"))?;
    Ok(json!(owner))
}

fn make_peer_key(conv_id: &str, agent_id: &str) -> String {
    if agent_id.is_empty() {
        conv_id.to_owned()
    } else {
        format!("{conv_id}#{agent_id}")
    }
}

fn peer_key_from_obj(peer: &Map<String, Value>) -> String {
    let conv = peer.get("convId").and_then(Value::as_str).unwrap_or("");
    let agent = peer.get("agentId").and_then(Value::as_str).unwrap_or("");
    make_peer_key(conv, agent)
}

fn peer_label_from_obj(peer: &Map<String, Value>) -> String {
    let agent = peer.get("agentId").and_then(Value::as_str).unwrap_or("");
    if !agent.is_empty() {
        let parent = peer
            .get("parentTitle")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                peer.get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        return if parent.is_empty() {
            agent.to_owned()
        } else {
            format!("{agent} (in {parent})")
        };
    }
    if let Some(title) = peer
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return title.to_owned();
    }
    let conv = peer.get("convId").and_then(Value::as_str).unwrap_or("");
    format!("conv {}", chars_prefix(conv, 8))
}

fn compute_peer_status(peer: &Map<String, Value>, now: f64) -> &'static str {
    if peer.get("_departing").is_some_and(py_truthy) {
        return "idle";
    }
    let last_beat_ms = peer.get("lastBeatTs").and_then(as_f64_loose).unwrap_or(0.0);
    let age = now - last_beat_ms / 1000.0;
    if age <= PRESENCE_ACTIVE_TTL_SEC {
        "active"
    } else {
        "idle"
    }
}

fn peer_status_label(peer: &Map<String, Value>, status: &str) -> String {
    if status != "active" {
        return "idle".to_owned();
    }
    if let Some(current_file) = peer
        .get("currentFile")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return format!("editing {current_file}");
    }
    let phase = peer.get("phase").and_then(Value::as_str).unwrap_or("");
    if !phase.is_empty() && phase != "working" && phase != "generating" {
        return format!("working ({phase})");
    }
    if phase == "generating" {
        "generating".to_owned()
    } else {
        "working".to_owned()
    }
}

fn decorate_peer(peer: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let status = compute_peer_status(peer, now);
    let mut decorated = peer.clone();
    decorated.shift_remove("_departing");
    decorated.shift_remove("_idleEmitted");
    decorated.insert("status".into(), Value::String(status.to_owned()));
    decorated.insert(
        "statusLabel".into(),
        Value::String(peer_status_label(peer, status)),
    );
    decorated
}

fn op_presence_peer_key(payload: &Value) -> TailResult<Value> {
    let conv_id = get_str(payload, "conv_id");
    let agent_id = get_str(payload, "agent_id");
    Ok(Value::String(make_peer_key(conv_id, agent_id)))
}

fn op_presence_peer_label(payload: &Value) -> TailResult<Value> {
    let peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    Ok(Value::String(peer_label_from_obj(&peer)))
}

fn op_presence_compute_status(payload: &Value) -> TailResult<Value> {
    let peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    Ok(Value::String(compute_peer_status(&peer, now).to_owned()))
}

fn op_presence_status_label(payload: &Value) -> TailResult<Value> {
    let peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let status = get_str(payload, "status");
    Ok(Value::String(peer_status_label(&peer, status)))
}

fn op_presence_decorate(payload: &Value) -> TailResult<Value> {
    let peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    Ok(Value::Object(decorate_peer(&peer, now)))
}

fn op_presence_bounded_sweep_interval(payload: &Value) -> TailResult<Value> {
    let seconds = match payload.get("interval").and_then(as_f64_loose) {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => return Ok(json!(10.0)),
    };
    let bounded = seconds.clamp(0.1, PRESENCE_ACTIVE_TTL_SEC);
    Ok(json!(bounded))
}

fn op_presence_detect_overlaps(payload: &Value) -> TailResult<Value> {
    let peers = opt_arr(payload, "peers").unwrap_or(&[]);
    let exclude_key = opt_str(payload, "exclude_key");

    let mut by_path: IndexMap<String, IndexMap<String, &Map<String, Value>>> = IndexMap::new();
    for item in peers {
        let Some(p) = item.as_object() else {
            continue;
        };
        let key = peer_key_from_obj(p);
        if key.is_empty() {
            continue;
        }
        let mut seen_here: HashSet<&str> = HashSet::new();
        if let Some(files) = p.get("files").and_then(Value::as_array) {
            for f_val in files {
                let Some(f) = f_val.as_str() else {
                    continue;
                };
                if f.is_empty() || !seen_here.insert(f) {
                    continue;
                }
                by_path
                    .entry(f.to_owned())
                    .or_default()
                    .insert(key.clone(), p);
            }
        }
    }

    let mut advisories: Vec<Value> = Vec::new();
    for (path, holders) in by_path {
        if holders.len() < 2 {
            continue;
        }
        let keys: Vec<String> = holders.keys().cloned().collect();
        if let Some(ex) = exclude_key {
            if !keys.iter().any(|k| k == ex) {
                continue;
            }
        }
        let labels: Vec<String> = keys
            .iter()
            .map(|k| peer_label_from_obj(holders[k]))
            .collect();
        let who = if labels.len() == 2 {
            format!("{} and {}", labels[0], labels[1])
        } else {
            let head = labels[..labels.len() - 1].join(", ");
            format!("{head}, and {}", labels[labels.len() - 1])
        };
        let message = format!("{who} are concurrently editing {path}");
        advisories.push(json!({
            "path": path,
            "peers": keys,
            "message": message,
        }));
    }
    Ok(Value::Array(advisories))
}

fn op_presence_announce(payload: &Value) -> TailResult<Value> {
    let existing = opt_obj(payload, "existing").cloned().unwrap_or_default();
    let conv_id = req_str(payload, "conv_id")?;
    let agent_id = get_str(payload, "agent_id");
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let timestamp_ms = (now * 1000.0) as i64;

    let pick = |field: &str, existing_key: &str| -> String {
        let incoming = get_str(payload, field);
        if !incoming.is_empty() {
            incoming.to_owned()
        } else {
            existing
                .get(existing_key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        }
    };

    let current_file = existing
        .get("currentFile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let files = existing
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let started_ts = existing
        .get("startedTs")
        .cloned()
        .unwrap_or_else(|| json!(timestamp_ms));

    let mut peer = Map::new();
    peer.insert("convId".into(), Value::String(conv_id.to_owned()));
    peer.insert("agentId".into(), Value::String(pick("agent_id", "agentId")));
    peer.insert(
        "parentTitle".into(),
        Value::String(pick("parent_title", "parentTitle")),
    );
    peer.insert("taskId".into(), Value::String(pick("task_id", "taskId")));
    peer.insert("runId".into(), Value::String(pick("run_id", "runId")));
    peer.insert("title".into(), Value::String(pick("title", "title")));
    peer.insert(
        "objective".into(),
        Value::String(pick("objective", "objective")),
    );
    peer.insert("phase".into(), Value::String(pick("phase", "phase")));
    peer.insert("currentFile".into(), Value::String(current_file));
    peer.insert("files".into(), Value::Array(files));
    peer.insert("startedTs".into(), started_ts);
    peer.insert("lastBeatTs".into(), json!(timestamp_ms));

    let decorated = decorate_peer(&peer, now);
    let key = make_peer_key(conv_id, agent_id);
    Ok(json!({
        "key": key,
        "peer": Value::Object(peer),
        "decorated": Value::Object(decorated),
    }))
}

fn op_presence_heartbeat(payload: &Value) -> TailResult<Value> {
    let mut peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let phase = get_str(payload, "phase");
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let previous_status = compute_peer_status(&peer, now);
    let previous_phase = peer
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    peer.insert("lastBeatTs".into(), json!((now * 1000.0) as i64));
    if !phase.is_empty() {
        peer.insert("phase".into(), Value::String(phase.to_owned()));
    }
    peer.shift_remove("_departing");
    peer.shift_remove("_idleEmitted");

    let changed = previous_status != "active" || (!phase.is_empty() && phase != previous_phase);
    let decorated = if changed {
        Value::Object(decorate_peer(&peer, now))
    } else {
        Value::Null
    };
    Ok(json!({
        "peer": Value::Object(peer),
        "decorated": decorated,
    }))
}

fn op_presence_record_files(payload: &Value) -> TailResult<Value> {
    let mut peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let file_list = opt_arr(payload, "file_list").unwrap_or(&[]);
    let phase = get_str(payload, "phase");
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let paths: Vec<String> = file_list
        .iter()
        .filter_map(|item| {
            item.as_object()
                .and_then(|obj| obj.get("path"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();

    let mut files: Vec<Value> = peer
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen: HashSet<String> = files
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    for path in &paths {
        if seen.insert(path.clone()) {
            files.push(Value::String(path.clone()));
        }
    }
    peer.insert("files".into(), Value::Array(files));
    if let Some(last) = paths.last() {
        peer.insert("currentFile".into(), Value::String(last.clone()));
    }
    if !phase.is_empty() {
        peer.insert("phase".into(), Value::String(phase.to_owned()));
    }
    peer.insert("lastBeatTs".into(), json!((now * 1000.0) as i64));
    peer.shift_remove("_departing");
    peer.shift_remove("_idleEmitted");

    let decorated = decorate_peer(&peer, now);
    Ok(json!({
        "peer": Value::Object(peer),
        "decorated": Value::Object(decorated),
        "has_paths": !paths.is_empty(),
    }))
}

fn op_presence_mark_idle(payload: &Value) -> TailResult<Value> {
    let mut peer = opt_obj(payload, "peer").cloned().unwrap_or_default();
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    peer.insert("_departing".into(), Value::Bool(true));
    peer.insert("_idleEmitted".into(), Value::Bool(true));
    peer.insert("currentFile".into(), Value::String(String::new()));
    let decorated = decorate_peer(&peer, now);
    Ok(json!({
        "peer": Value::Object(peer),
        "decorated": Value::Object(decorated),
    }))
}

fn op_presence_snapshot_peers(payload: &Value) -> TailResult<Value> {
    let peers = opt_obj(payload, "peers").cloned().unwrap_or_default();
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let mut out: Vec<Value> = Vec::new();
    for (_key, val) in &peers {
        if let Some(peer) = val.as_object() {
            if compute_peer_status(peer, now) == "active" {
                out.push(Value::Object(decorate_peer(peer, now)));
            }
        }
    }
    Ok(Value::Array(out))
}

fn op_presence_sweep(payload: &Value) -> TailResult<Value> {
    let scopes = opt_arr(payload, "scopes").unwrap_or(&[]);
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let mut reaped: i64 = 0;
    let mut patches: Vec<Value> = Vec::new();
    let mut removals: Vec<Value> = Vec::new();
    let mut transitions: Vec<Value> = Vec::new();
    let mut departed: Vec<Value> = Vec::new();

    for (scope_idx, scope_val) in scopes.iter().enumerate() {
        let Some(scope_obj) = scope_val.as_object() else {
            continue;
        };
        let owner = scope_obj.get("owner").and_then(as_i64_loose).unwrap_or(0);
        let root = scope_obj.get("root").and_then(Value::as_str).unwrap_or("");
        let Some(peers) = scope_obj.get("peers").and_then(Value::as_object) else {
            continue;
        };
        for (key, peer_val) in peers {
            let Some(peer) = peer_val.as_object() else {
                continue;
            };
            let last_beat_ms = peer.get("lastBeatTs").and_then(as_f64_loose).unwrap_or(0.0);
            let age = now - last_beat_ms / 1000.0;
            if age > PRESENCE_IDLE_TTL_SEC {
                reaped += 1;
                removals.push(json!({ "scope_idx": scope_idx, "key": key }));
                let conv_id = peer.get("convId").and_then(Value::as_str).unwrap_or("");
                let agent_id = peer.get("agentId").and_then(Value::as_str).unwrap_or("");
                departed.push(json!({
                    "owner": owner,
                    "root": root,
                    "peer": { "convId": conv_id, "agentId": agent_id },
                }));
                continue;
            }
            let status = compute_peer_status(peer, now);
            let idle_emitted = peer.get("_idleEmitted").is_some_and(py_truthy);
            if status == "idle" && !idle_emitted {
                patches.push(json!({
                    "scope_idx": scope_idx,
                    "key": key,
                    "set": { "_idleEmitted": true },
                    "remove": [],
                }));
                let mut copy = peer.clone();
                copy.insert("_idleEmitted".into(), Value::Bool(true));
                transitions.push(json!({
                    "owner": owner,
                    "root": root,
                    "peer": Value::Object(decorate_peer(&copy, now)),
                }));
            } else if status == "active" && idle_emitted {
                patches.push(json!({
                    "scope_idx": scope_idx,
                    "key": key,
                    "set": {},
                    "remove": ["_idleEmitted"],
                }));
            }
        }
    }

    Ok(json!({
        "reaped": reaped,
        "patches": patches,
        "removals": removals,
        "transitions": transitions,
        "departed": departed,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 3: cross_dc
// ═══════════════════════════════════════════════════════════════════════════

fn op_cross_dc_apply_config(payload: &Value) -> TailResult<Value> {
    let cfg = opt_obj(payload, "cfg").cloned().unwrap_or_default();
    let enabled = cfg.get("enabled") != Some(&Value::Bool(false));

    let mut slow_threshold_s = opt_f64(payload, "slow_threshold_s").unwrap_or(0.010);
    let mut very_slow_threshold_s = opt_f64(payload, "very_slow_threshold_s").unwrap_or(0.030);
    let mut slow_mult = payload
        .get("slow_timeout_multiplier")
        .cloned()
        .unwrap_or_else(|| json!(3));
    let mut very_slow_mult = payload
        .get("very_slow_timeout_multiplier")
        .cloned()
        .unwrap_or_else(|| json!(5));

    if let Some(v) = cfg.get("slow_threshold_ms").and_then(as_f64_loose) {
        slow_threshold_s = v / 1000.0;
    }
    if let Some(v) = cfg.get("very_slow_threshold_ms").and_then(as_f64_loose) {
        very_slow_threshold_s = v / 1000.0;
    }
    if let Some(v) = cfg.get("slow_timeout_multiplier") {
        slow_mult = v.clone();
    }
    if let Some(v) = cfg.get("very_slow_timeout_multiplier") {
        very_slow_mult = v.clone();
    }

    let mut cluster_envs: Vec<String> = opt_arr(payload, "default_cluster_envs")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if let Some(custom) = cfg
        .get("cluster_mounts_env")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        cluster_envs.insert(0, custom.to_owned());
    }

    let mut idc_envs: Vec<String> = opt_arr(payload, "default_idc_envs")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if let Some(custom) = cfg
        .get("local_idc_env")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        idc_envs.insert(0, custom.to_owned());
    }

    Ok(json!({
        "enabled": enabled,
        "slow_threshold_s": slow_threshold_s,
        "very_slow_threshold_s": very_slow_threshold_s,
        "slow_timeout_multiplier": slow_mult,
        "very_slow_timeout_multiplier": very_slow_mult,
        "cluster_envs": cluster_envs,
        "idc_envs": idc_envs,
    }))
}

fn op_cross_dc_parse_cluster_mounts(payload: &Value) -> TailResult<Value> {
    let raw = get_str(payload, "raw");
    if raw.is_empty() {
        return Ok(json!({}));
    }
    let mut clusters: IndexMap<String, Vec<String>> = IndexMap::new();
    for entry in raw.split(',') {
        let entry = py_strip(entry);
        let Some((name_part, path_part)) = entry.split_once(':') else {
            continue;
        };
        let cluster_name = py_strip(name_part);
        let mount_path = py_strip(path_part);
        if cluster_name.is_empty() || mount_path.is_empty() {
            continue;
        }
        let paths = clusters.entry(cluster_name.to_owned()).or_default();
        if !paths.iter().any(|p| p == mount_path) {
            paths.push(mount_path.to_owned());
        }
    }
    let mut out = Map::new();
    for (k, v) in clusters {
        out.insert(k, Value::Array(v.into_iter().map(Value::String).collect()));
    }
    Ok(Value::Object(out))
}

fn op_cross_dc_build_path_index(payload: &Value) -> TailResult<Value> {
    let clusters = opt_obj(payload, "clusters").cloned().unwrap_or_default();
    let mut index: IndexMap<String, String> = IndexMap::new();
    for (cluster_name, paths_val) in &clusters {
        let Some(paths) = paths_val.as_array() else {
            continue;
        };
        for p_val in paths {
            let Some(p) = p_val.as_str() else {
                continue;
            };
            let key = format!("{}/", p.trim_end_matches('/'));
            index.insert(key, cluster_name.clone());
        }
    }
    let mut entries: Vec<(String, String)> = index.into_iter().collect();
    entries.sort_by_key(|a| std::cmp::Reverse(a.0.chars().count()));
    let mut out = Map::new();
    for (k, v) in entries {
        out.insert(k, Value::String(v));
    }
    Ok(Value::Object(out))
}

fn op_cross_dc_evaluate_benchmark(payload: &Value) -> TailResult<Value> {
    let probes_map = opt_obj(payload, "probes").cloned().unwrap_or_default();
    let slow_threshold_s = opt_f64(payload, "slow_threshold_s").unwrap_or(0.010);
    let very_slow_threshold_s = opt_f64(payload, "very_slow_threshold_s").unwrap_or(0.030);

    let mut latencies = Map::new();
    let mut local: Vec<String> = Vec::new();
    let mut logs: Vec<Value> = Vec::new();

    for (cluster_name, samples_val) in &probes_map {
        let mut samples: Vec<f64> = samples_val
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(as_f64_loose)
                    .filter(|v| v.is_finite())
                    .collect()
            })
            .unwrap_or_default();
        if samples.is_empty() {
            latencies.insert(cluster_name.clone(), Value::Null);
            logs.push(json!({
                "level": "warning",
                "message": format!("[CrossDC] All probes failed for cluster {cluster_name}"),
            }));
            continue;
        }
        samples.sort_by(f64::total_cmp);
        let median_lat = samples[samples.len() / 2];
        latencies.insert(cluster_name.clone(), json!(median_lat));
        let ms = median_lat * 1000.0;
        if median_lat < slow_threshold_s {
            local.push(cluster_name.clone());
            logs.push(json!({
                "level": "info",
                "message": format!("[CrossDC] Cluster {cluster_name:<20} → {ms:.1}ms (LOCAL)"),
            }));
        } else if median_lat < very_slow_threshold_s {
            logs.push(json!({
                "level": "info",
                "message": format!("[CrossDC] Cluster {cluster_name:<20} → {ms:.1}ms (SLOW — likely cross-DC)"),
            }));
        } else {
            logs.push(json!({
                "level": "info",
                "message": format!("[CrossDC] Cluster {cluster_name:<20} → {ms:.1}ms (VERY SLOW — cross-DC)"),
            }));
        }
    }

    Ok(json!({
        "latencies": Value::Object(latencies),
        "local": local,
        "logs": logs,
    }))
}

fn match_cluster_prefix<'a>(
    abs_path: &str,
    path_to_cluster: &'a Map<String, Value>,
) -> Option<&'a str> {
    if abs_path.is_empty() || path_to_cluster.is_empty() {
        return None;
    }
    let normalized = format!("{}/", abs_path.trim_end_matches('/'));
    for (prefix, cluster_val) in path_to_cluster {
        if normalized.starts_with(prefix.as_str()) {
            return cluster_val.as_str();
        }
    }
    None
}

fn op_cross_dc_match_cluster(payload: &Value) -> TailResult<Value> {
    let abs_path = get_str(payload, "abs_path");
    let index = opt_obj(payload, "path_to_cluster")
        .cloned()
        .unwrap_or_default();
    match match_cluster_prefix(abs_path, &index) {
        Some(c) => Ok(Value::String(c.to_owned())),
        None => Ok(Value::Null),
    }
}

fn op_cross_dc_classify_path(payload: &Value) -> TailResult<Value> {
    let abs_path = get_str(payload, "abs_path");
    let index = opt_obj(payload, "path_to_cluster")
        .cloned()
        .unwrap_or_default();
    let clusters = opt_obj(payload, "clusters").cloned().unwrap_or_default();
    let local_clusters: HashSet<&str> = opt_arr(payload, "local_clusters")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let local_idc = get_str(payload, "local_idc");
    let slow_threshold_s = opt_f64(payload, "slow_threshold_s").unwrap_or(0.010);
    let very_slow_threshold_s = opt_f64(payload, "very_slow_threshold_s").unwrap_or(0.030);
    let slow_mult = payload
        .get("slow_timeout_multiplier")
        .cloned()
        .unwrap_or_else(|| json!(3));
    let very_slow_mult = payload
        .get("very_slow_timeout_multiplier")
        .cloned()
        .unwrap_or_else(|| json!(5));

    let cluster = match_cluster_prefix(abs_path, &index);
    let is_cross_dc = cluster.is_some_and(|c| !local_clusters.contains(c));
    let latency_s = cluster
        .and_then(|c| clusters.get(c))
        .and_then(Value::as_object)
        .and_then(|info| info.get("latency_s"))
        .and_then(as_f64_loose);

    let latency_class = match latency_s {
        None => "unknown",
        Some(lat) if lat < slow_threshold_s => "local",
        Some(lat) if lat < very_slow_threshold_s => "slow",
        Some(_) => "very_slow",
    };

    let timeout_multiplier = match latency_class {
        "slow" => slow_mult,
        "very_slow" => very_slow_mult,
        _ => json!(1.0),
    };

    let warning = if let Some(c) = cluster {
        if local_clusters.contains(c) {
            String::new()
        } else {
            let lat_str = match latency_s {
                Some(lat) => format!("{}ms", py_round_i64(lat * 1000.0)),
                None => "?ms".to_owned(),
            };
            format!(
                "⚠️ Cross-datacenter path detected: cluster={c}, latency={lat_str}, local_idc={local_idc}. File operations will be slower than usual."
            )
        }
    } else {
        String::new()
    };

    Ok(json!({
        "cluster": cluster,
        "is_cross_dc": is_cross_dc,
        "latency_s": latency_s,
        "latency_class": latency_class,
        "timeout_multiplier": timeout_multiplier,
        "warning": warning,
    }))
}

fn op_cross_dc_format_status(payload: &Value) -> TailResult<Value> {
    let local_idc = get_str(payload, "local_idc");
    let clusters = opt_obj(payload, "clusters").cloned().unwrap_or_default();
    let local_set: BTreeSet<String> = opt_arr(payload, "local_clusters")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let initialized = get_bool(payload, "initialized", false);
    let benchmark_done = get_bool(payload, "benchmark_done", false);
    let last_benchmark = opt_f64(payload, "last_benchmark").unwrap_or(0.0);
    let now_monotonic = opt_f64(payload, "now_monotonic").unwrap_or(0.0);

    let mut out_clusters = Map::new();
    for (name, info_val) in &clusters {
        let Some(info) = info_val.as_object() else {
            continue;
        };
        let paths = info
            .get("paths")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let latency_ms = match info.get("latency_s").and_then(as_f64_loose) {
            Some(lat) if lat != 0.0 => json!(py_round(lat * 1000.0, 1)),
            _ => Value::Null,
        };
        out_clusters.insert(
            name.clone(),
            json!({
                "paths": paths,
                "latency_ms": latency_ms,
                "is_local": local_set.contains(name),
            }),
        );
    }

    let last_benchmark_ago_s = if last_benchmark != 0.0 {
        json!(py_round(now_monotonic - last_benchmark, 0))
    } else {
        Value::Null
    };

    Ok(json!({
        "local_idc": local_idc,
        "clusters": Value::Object(out_clusters),
        "local_clusters": local_set.into_iter().collect::<Vec<_>>(),
        "initialized": initialized,
        "benchmark_done": benchmark_done,
        "last_benchmark_ago_s": last_benchmark_ago_s,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 4: server_boot
// ═══════════════════════════════════════════════════════════════════════════

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let stripped = host.trim_matches(|c| c == '[' || c == ']');
    let addr_part = stripped.split('%').next().unwrap_or(stripped);
    let Ok(addr) = addr_part.parse::<IpAddr>() else {
        return false;
    };
    match addr {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                mapped.is_loopback()
            } else {
                v6.is_loopback()
            }
        }
    }
}

fn op_server_boot_loopback_host(payload: &Value) -> TailResult<Value> {
    let host = req_str(payload, "host")?;
    Ok(Value::Bool(is_loopback_host(host)))
}

fn op_server_boot_check_network_bind(payload: &Value) -> TailResult<Value> {
    let host = req_str(payload, "host")?;
    let auth_mode = req_str(payload, "auth_mode")?;
    let allowed = !(auth_mode == "open" && !is_loopback_host(host));
    let message = if allowed {
        String::new()
    } else {
        format!(
            "refusing to serve auth mode {} (no credential) on {}, which is not a loopback address: bind 127.0.0.1 (--host 127.0.0.1 or BIND_HOST=127.0.0.1), or require credentials (TOFU_AUTH_MODE=private).",
            py_str_repr(auth_mode),
            py_str_repr(host),
        )
    };
    Ok(json!({ "allowed": allowed, "message": message }))
}

fn op_server_boot_parse_lock_entry(payload: &Value) -> TailResult<Value> {
    let entry = py_strip(get_str(payload, "line"));
    if entry.is_empty() || !entry.contains('@') {
        return Ok(json!({ "pid": Value::Null, "host": Value::Null }));
    }
    let (pid_str, host_raw) = entry.split_once('@').unwrap_or(("", ""));
    let host_trimmed = py_strip(host_raw);
    let host = if host_trimmed.is_empty() {
        Value::Null
    } else {
        Value::String(host_trimmed.to_owned())
    };
    let pid = match py_strip(pid_str).parse::<i64>() {
        Ok(p) => json!(p),
        Err(_) => Value::Null,
    };
    Ok(json!({ "pid": pid, "host": host }))
}

fn op_server_boot_classify_cmdline(payload: &Value) -> TailResult<Value> {
    let readable = get_bool(payload, "readable", true);
    if !readable {
        return Ok(Value::Bool(true));
    }
    let cmdline = get_str(payload, "cmdline");
    if py_strip(cmdline).is_empty() {
        return Ok(Value::Bool(true));
    }
    Ok(Value::Bool(
        cmdline.contains("server.py") || cmdline.contains("local_kernel.py"),
    ))
}

fn op_server_boot_format_heartbeat(payload: &Value) -> TailResult<Value> {
    let pid = payload.get("pid").cloned().unwrap_or(Value::Null);
    let ts = payload.get("ts").cloned().unwrap_or(Value::Null);
    let phase = get_str(payload, "phase");
    let doc = json!({ "pid": pid, "ts": ts, "phase": phase });
    Ok(Value::String(py_json_dumps(&doc, false, true, false)))
}

fn parse_heartbeat_raw(raw: &str) -> (Option<i64>, Option<f64>, Option<Value>) {
    let text = if raw.is_empty() { "{}" } else { raw };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return (None, None, None);
    };
    let pid_opt = match map.get("pid") {
        None | Some(Value::Null) => None,
        Some(v) => match as_i64_loose(v) {
            Some(p) => Some(p),
            None => return (None, None, None),
        },
    };
    let ts_opt = match map.get("ts") {
        None | Some(Value::Null) => None,
        Some(v) => match as_f64_loose(v) {
            Some(t) => Some(t),
            None => return (None, None, None),
        },
    };
    let state = if let (Some(pid), Some(ts)) = (pid_opt, ts_opt) {
        let phase = match map.get("phase") {
            None | Some(Value::Null) => "serving".to_owned(),
            Some(v) if !py_truthy(v) => "serving".to_owned(),
            Some(v) => py_str(v),
        };
        if phase == "booting" || phase == "serving" {
            Some(json!({ "pid": pid, "ts": ts, "phase": phase }))
        } else {
            None
        }
    } else {
        None
    };
    (pid_opt, ts_opt, state)
}

fn op_server_boot_parse_heartbeat(payload: &Value) -> TailResult<Value> {
    let raw = get_str(payload, "raw");
    let (pid, ts, state) = parse_heartbeat_raw(raw);
    Ok(json!({
        "pid": pid,
        "ts": ts,
        "state": state,
    }))
}

fn compute_heartbeat_thresholds(loop_env: &str, boot_env: &str) -> (f64, f64) {
    let loop_trimmed = py_strip(loop_env);
    let mut bump = if loop_trimmed.is_empty() {
        1.0
    } else {
        loop_trimmed
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
    };
    if bump <= 0.0 {
        bump = 1.0;
    }
    let serving = 30.0_f64.max(bump * 3.0);

    let boot_trimmed = py_strip(boot_env);
    let boot_val = if boot_trimmed.is_empty() {
        180.0
    } else {
        boot_trimmed
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(180.0)
    };
    let booting = boot_val.clamp(60.0, 900.0);
    (serving, booting)
}

fn op_server_boot_heartbeat_thresholds(payload: &Value) -> TailResult<Value> {
    let (serving, booting) =
        compute_heartbeat_thresholds(get_str(payload, "loop_env"), get_str(payload, "boot_env"));
    Ok(json!({ "serving": serving, "booting": booting }))
}

fn op_server_boot_eval_wedge_age(payload: &Value) -> TailResult<Value> {
    let Some(raw) = opt_str(payload, "raw_heartbeat") else {
        return Ok(Value::Null);
    };
    let target_pid = opt_i64(payload, "pid").unwrap_or(-1);
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let (_pid, _ts, state_opt) = parse_heartbeat_raw(raw);
    let Some(state) = state_opt else {
        return Ok(Value::Null);
    };
    let rec_pid = state.get("pid").and_then(Value::as_i64).unwrap_or(-1);
    if rec_pid != target_pid {
        return Ok(Value::Null);
    }
    let rec_ts = state.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
    let phase = state
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("serving");
    let (serving_thresh, booting_thresh) =
        compute_heartbeat_thresholds(get_str(payload, "loop_env"), get_str(payload, "boot_env"));
    let threshold = if phase == "booting" {
        booting_thresh
    } else {
        serving_thresh
    };
    let age = now - rec_ts;
    if age < 0.0 || age <= threshold {
        return Ok(Value::Null);
    }
    Ok(json!(age))
}

fn op_server_boot_validate_serve_mode(payload: &Value) -> TailResult<Value> {
    let mode_val = payload.get("mode").unwrap_or(&Value::Null);
    if let Some(s) = mode_val.as_str() {
        if s == "http" || s == "https" {
            return Ok(Value::String(s.to_owned()));
        }
    }
    Err(TailError::value(format!(
        "serve mode must be http|https, got {}",
        crate::pycompat::py_repr(mode_val)
    )))
}

fn fmt_opt_i64(v: Option<i64>) -> String {
    v.map_or_else(|| "None".to_owned(), |n| n.to_string())
}

fn fmt_opt_str(v: Option<&str>) -> String {
    v.map_or_else(|| "None".to_owned(), str::to_owned)
}

fn op_server_boot_decide_reclaim(payload: &Value) -> TailResult<Value> {
    let pid = opt_i64(payload, "pid");
    let host = opt_str(payload, "host");
    let hostname = get_str(payload, "hostname");
    let is_live_server = opt_bool(payload, "is_live_server");
    let wedge_age = opt_f64(payload, "wedge_age");
    let serving_threshold = opt_f64(payload, "serving_threshold").unwrap_or(30.0);

    if pid.is_none() && host.is_none() {
        return Ok(json!({
            "action": "refuse",
            "log_level": "critical",
            "log_message": "[Lock] contended instance lock has no readable <pid>@<host> entry — refusing to reclaim (a live peer may hold it)",
        }));
    }
    if let Some(h) = host.filter(|s| !s.is_empty()) {
        if h != hostname {
            return Ok(json!({
                "action": "refuse",
                "log_level": "critical",
                "log_message": format!(
                    "[Lock] instance lock held by another host: pid={} host={} (we are {}) — refusing to reclaim a foreign lock (cross-host is PG-heartbeat territory)",
                    fmt_opt_i64(pid), h, hostname
                ),
            }));
        }
    }
    if pid.is_some() {
        match is_live_server {
            None => {
                return Ok(json!({
                    "action": "check_live",
                    "log_level": Value::Null,
                    "log_message": Value::Null,
                }));
            }
            Some(true) => {
                if let Some(age) = wedge_age {
                    return Ok(json!({
                        "action": "refuse",
                        "log_level": "critical",
                        "log_message": format!(
                            "[Lock] instance lock held by a WEDGED local server (pid={} host={}) — loop heartbeat stale {:.1}s (threshold={:.1}s); preserving live owner until it exits or explicitly releases the lock",
                            fmt_opt_i64(pid), fmt_opt_str(host), age, serving_threshold
                        ),
                    }));
                }
                return Ok(json!({
                    "action": "refuse",
                    "log_level": "critical",
                    "log_message": format!(
                        "[Lock] instance lock held by a LIVE local server (pid={} host={}) — another instance is genuinely running",
                        fmt_opt_i64(pid), fmt_opt_str(host)
                    ),
                }));
            }
            Some(false) => {}
        }
    }
    Ok(json!({
        "action": "reclaim",
        "log_level": "warning",
        "log_message": format!(
            "[Lock] reclaiming stale lock pid={} host={} (dead)",
            fmt_opt_i64(pid), fmt_opt_str(host)
        ),
    }))
}

fn op_server_boot_plan_host_era_retirement(payload: &Value) -> TailResult<Value> {
    let entry = py_strip(get_str(payload, "entry_line"));
    let era_line = py_strip(get_str(payload, "era_line"));
    let hostname = get_str(payload, "hostname");
    let current_owner = opt_obj(payload, "current_owner");

    let (pid_str, host_raw) = match entry.split_once('@') {
        Some((p, h)) => (p, h),
        None => (entry, ""),
    };
    let host = py_strip(host_raw);
    if host.is_empty() {
        return Ok(json!({ "action": "none" }));
    }
    if host != hostname {
        return Ok(json!({
            "action": "retire_host",
            "host": host,
            "pid_str": pid_str,
            "evidence": { "lock": entry },
        }));
    }
    // Same host: inspect era_line
    if era_line.is_empty() {
        return Ok(json!({ "action": "none" }));
    }
    let Ok(Value::Object(era)) = serde_json::from_str::<Value>(era_line) else {
        return Ok(json!({ "action": "none" }));
    };
    let Some(current) = current_owner else {
        return Ok(json!({ "action": "none" }));
    };
    let era_boot = era.get("boot").unwrap_or(&Value::Null);
    let era_ns = era.get("pid_namespace").unwrap_or(&Value::Null);
    let cur_boot = current.get("boot").unwrap_or(&Value::Null);
    let cur_ns = current.get("pid_namespace").unwrap_or(&Value::Null);
    if py_eq(era_boot, cur_boot) && py_eq(era_ns, cur_ns) {
        return Ok(json!({ "action": "none" }));
    }
    let mut record_era = era.clone();
    record_era.insert("host".into(), Value::String(host.to_owned()));
    Ok(json!({
        "action": "retire_era",
        "host": host,
        "entry": entry,
        "era": Value::Object(era.clone()),
        "record_era": Value::Object(record_era),
        "evidence": { "lock": entry, "era": Value::Object(era) },
    }))
}

fn op_server_boot_format_lock_stamp(payload: &Value) -> TailResult<Value> {
    let pid = opt_i64(payload, "pid").unwrap_or(0);
    let hostname = get_str(payload, "hostname");
    let era_str = if let Some(current) = opt_obj(payload, "current_owner") {
        let mut obj = Map::new();
        obj.insert(
            "boot".into(),
            current.get("boot").cloned().unwrap_or(Value::Null),
        );
        obj.insert(
            "pid_namespace".into(),
            current.get("pid_namespace").cloned().unwrap_or(Value::Null),
        );
        format!(
            "{}\n",
            py_json_dumps(&Value::Object(obj), false, true, false)
        )
    } else {
        String::new()
    };
    Ok(Value::String(format!("{pid}@{hostname}\n{era_str}")))
}

fn format_project_owned_msg(
    project_path: &str,
    lock_path: &str,
    pid: i64,
    host: Option<&str>,
    cmdline: Option<&str>,
) -> String {
    let h = host.filter(|s| !s.is_empty()).unwrap_or("?");
    let cmd = cmdline
        .filter(|s| !s.is_empty())
        .unwrap_or("command line unreadable");
    format!(
        "TOFU_PROJECT_PATH={project_path} is owned by the live server {pid}@{h} ({cmd}), which holds {lock_path}. A server on its own data root must not serve another server's project: set TOFU_PROJECT_PATH to a scratch or workspace path."
    )
}

fn op_server_boot_format_project_owned_msg(payload: &Value) -> TailResult<Value> {
    let project_path = get_str(payload, "project_path");
    let lock_path = get_str(payload, "lock_path");
    let pid = opt_i64(payload, "pid").unwrap_or(0);
    let host = opt_str(payload, "host");
    let cmdline = opt_str(payload, "cmdline");
    Ok(Value::String(format_project_owned_msg(
        project_path,
        lock_path,
        pid,
        host,
        cmdline,
    )))
}

fn op_server_boot_decide_project_ownership(payload: &Value) -> TailResult<Value> {
    let project_path = get_str(payload, "project_path");
    let project_lock = get_str(payload, "project_lock");
    let project_lock_real = get_str(payload, "project_lock_real");
    let own_lock_real = get_str(payload, "own_lock_real");
    if project_lock_real == own_lock_real {
        return Ok(json!({ "action": "allow" }));
    }
    let pid = opt_i64(payload, "pid");
    let self_pid = opt_i64(payload, "self_pid").unwrap_or(-1);
    let Some(pid_val) = pid else {
        return Ok(json!({ "action": "allow" }));
    };
    if pid_val == self_pid {
        return Ok(json!({ "action": "allow" }));
    }
    let Some(hostname) = opt_str(payload, "hostname") else {
        return Ok(json!({ "action": "need_hostname" }));
    };
    let host = opt_str(payload, "host");
    if let Some(h) = host.filter(|s| !s.is_empty()) {
        if h != hostname {
            return Ok(json!({
                "action": "refuse",
                "pid": pid_val,
                "host": h,
                "cmdline": Value::Null,
                "message": format_project_owned_msg(project_path, project_lock, pid_val, Some(h), None),
            }));
        }
    }
    match opt_bool(payload, "is_live_server") {
        None => Ok(json!({ "action": "check_live" })),
        Some(false) => Ok(json!({ "action": "allow" })),
        Some(true) => {
            let eff_host = host.filter(|s| !s.is_empty()).unwrap_or(hostname);
            let cmdline = opt_str(payload, "cmdline");
            Ok(json!({
                "action": "refuse",
                "pid": pid_val,
                "host": eff_host,
                "cmdline": cmdline,
                "message": format_project_owned_msg(project_path, project_lock, pid_val, Some(eff_host), cmdline),
            }))
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 5: resource_control
// ═══════════════════════════════════════════════════════════════════════════

const SAMPLE_FIELDS: &[&str] = &[
    "capacity",
    "used",
    "waiting",
    "completed",
    "errors",
    "blocked",
    "pressure",
    "ceiling",
];

fn op_rc_validate_owner(payload: &Value) -> TailResult<Value> {
    let uid_ok = payload
        .get("owner_user_id")
        .and_then(strict_int)
        .is_some_and(|id| id > 0);
    let task_ok = payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !py_strip(s).is_empty());
    if !uid_ok || !task_ok {
        return Err(TailError::value(
            "resource ownership requires a user and task identity",
        ));
    }
    Ok(Value::Bool(true))
}

fn filter_sample_map(values: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for &k in SAMPLE_FIELDS {
        if let Some(v) = values.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    out
}

fn op_rc_normalize_sample(payload: &Value) -> TailResult<Value> {
    let values = opt_obj(payload, "values").cloned().unwrap_or_default();
    Ok(Value::Object(filter_sample_map(&values)))
}

fn op_rc_merge_root_sample(payload: &Value) -> TailResult<Value> {
    let mut worker = opt_obj(payload, "worker").cloned().unwrap_or_default();
    let admitted = opt_obj(payload, "admitted").cloned().unwrap_or_default();
    let w_cap = worker.get("capacity").and_then(as_i64_loose).unwrap_or(0);
    let a_cap = admitted.get("capacity").and_then(as_i64_loose).unwrap_or(0);
    let merged_cap = if a_cap != 0 { w_cap.min(a_cap) } else { w_cap };
    let w_used = worker.get("used").and_then(as_i64_loose).unwrap_or(0);
    let a_used = admitted.get("used").and_then(as_i64_loose).unwrap_or(0);
    worker.insert("capacity".into(), json!(merged_cap));
    worker.insert("used".into(), json!(w_used.max(a_used)));
    if let Some(b) = admitted.get("blocked") {
        worker.insert("blocked".into(), b.clone());
    }
    if let Some(p) = admitted.get("pressure") {
        worker.insert("pressure".into(), p.clone());
    }
    Ok(Value::Object(filter_sample_map(&worker)))
}

fn op_rc_root_resize_plan(payload: &Value) -> TailResult<Value> {
    let current = opt_i64(payload, "current_capacity").unwrap_or(0);
    let target = opt_i64(payload, "target").unwrap_or(0);
    let has_adm = get_bool(payload, "has_admission_capacity", false);
    let order: Vec<&str> = if target < current {
        if has_adm {
            vec!["admission", "executor"]
        } else {
            vec!["executor"]
        }
    } else if has_adm {
        vec!["executor", "admission"]
    } else {
        vec!["executor"]
    };
    Ok(json!(order))
}

fn op_rc_swarm_sample(payload: &Value) -> TailResult<Value> {
    let snap = opt_obj(payload, "snapshot").cloned().unwrap_or_default();
    let active = snap.get("active").and_then(as_i64_loose).unwrap_or(0);
    let waiting = snap.get("waiting").and_then(as_i64_loose).unwrap_or(0);
    let accepted = snap.get("accepted").and_then(as_i64_loose).unwrap_or(0);
    let cancelled = snap.get("cancelled").and_then(as_i64_loose).unwrap_or(0);
    let completed = (accepted - active - waiting - cancelled).max(0);
    Ok(json!({
        "capacity": active.max(1),
        "used": active,
        "waiting": waiting,
        "completed": completed,
    }))
}

fn op_rc_frames_sample(payload: &Value) -> TailResult<Value> {
    let metrics = opt_obj(payload, "metrics").cloned().unwrap_or_default();
    let cap = metrics
        .get("frame_bytes_capacity")
        .and_then(as_i64_loose)
        .unwrap_or(0);
    let used = metrics
        .get("frame_buffer_memory_bytes")
        .or_else(|| metrics.get("frame_bytes_inflight"))
        .and_then(as_i64_loose)
        .unwrap_or(0);
    let waiting = metrics
        .get("frame_admission_waiting")
        .and_then(as_i64_loose)
        .unwrap_or(0);
    Ok(json!({
        "capacity": cap,
        "used": used,
        "waiting": waiting,
    }))
}

fn op_rc_launch_policy_doc(payload: &Value) -> TailResult<Value> {
    let mode = get_str(payload, "deployment_mode");
    let max_conc = opt_i64(payload, "max_task_concurrency").unwrap_or(1);
    let frame_max = opt_i64(payload, "frame_maximum_bytes").unwrap_or(1_i64 << 32);
    Ok(json!({
        "automatic": mode != "distributed",
        "root_maximum": max_conc,
        "child_maximum": max_conc,
        "frame_maximum": frame_max,
    }))
}

fn op_rc_diff_snapshot_changes(payload: &Value) -> TailResult<Value> {
    let before = opt_obj(payload, "before")
        .and_then(|m| m.get("resources"))
        .and_then(Value::as_object);
    let after = opt_obj(payload, "after")
        .and_then(|m| m.get("resources"))
        .and_then(Value::as_object);
    let mut changes = Map::new();
    if let Some(after_res) = after {
        for (name, val) in after_res {
            let prev = before.and_then(|b| b.get(name));
            if prev.is_none_or(|p| !py_eq(val, p)) {
                if let Some(obj) = val.as_object() {
                    changes.insert(
                        name.clone(),
                        json!({
                            "desired": obj.get("desired").cloned().unwrap_or(Value::Null),
                            "effective": obj.get("effective").cloned().unwrap_or(Value::Null),
                            "reason": obj.get("reason").cloned().unwrap_or(Value::Null),
                            "status": obj.get("status").cloned().unwrap_or(Value::Null),
                        }),
                    );
                }
            }
        }
    }
    Ok(Value::Object(changes))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcSample {
    capacity: i64,
    #[serde(default)]
    used: i64,
    #[serde(default)]
    waiting: i64,
    #[serde(default)]
    completed: i64,
    #[serde(default)]
    errors: i64,
    #[serde(default)]
    blocked: i64,
    #[serde(default)]
    pressure: bool,
    #[serde(default)]
    ceiling: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcSpec {
    id: String,
    unit: String,
    scope: String,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcControlPolicy {
    sample_seconds: f64,
    healthy_samples_before_growth: i64,
    cooldown_seconds: f64,
    evaluation_seconds: f64,
    stagnation_backoff_seconds: f64,
    growth_fraction: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcTrial {
    before: i64,
    baseline_rate: f64,
    start_completed: i64,
    started: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcResourceState {
    minimum: i64,
    maximum: i64,
    automatic: bool,
    desired: i64,
    effective: i64,
    reason: String,
    status: String,
    last_change: Option<f64>,
    backoff_until: f64,
    healthy_samples: i64,
    previous_sample: Option<RcSample>,
    previous_time: f64,
    completion_rate: f64,
    trial: Option<RcTrial>,
    sample: RcSample,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcControllerState {
    id: String,
    revision: i64,
    closed: bool,
    specs: IndexMap<String, RcSpec>,
    policy: RcControlPolicy,
    states: IndexMap<String, RcResourceState>,
}

fn parse_rc_state(payload: &Value) -> TailResult<RcControllerState> {
    let val = payload
        .get("state")
        .ok_or_else(|| TailError::value("missing controller state"))?;
    serde_json::from_value(val.clone())
        .map_err(|e| TailError::value(format!("invalid controller state: {e}")))
}

fn parse_rc_sample(val: &Value) -> TailResult<RcSample> {
    serde_json::from_value(val.clone())
        .map_err(|e| TailError::value(format!("invalid resource sample: {e}")))
}

fn effective_tick_ceiling(maximum: i64, sample_ceiling: Option<i64>) -> i64 {
    match sample_ceiling {
        Some(c) if c != 0 => maximum.min(c),
        _ => maximum,
    }
}

fn op_rc_controller_init(payload: &Value) -> TailResult<Value> {
    let controller_id = req_str(payload, "controller_id")?.to_owned();
    let resources_val = payload
        .get("resources")
        .ok_or_else(|| TailError::value("missing resources catalog"))?;
    let specs_vec: Vec<RcSpec> = serde_json::from_value(resources_val.clone())
        .map_err(|e| TailError::value(format!("invalid resources catalog: {e}")))?;
    let mut specs = IndexMap::new();
    for spec in specs_vec {
        specs.insert(spec.id.clone(), spec);
    }
    let policy_val = payload
        .get("control")
        .ok_or_else(|| TailError::value("missing control policy"))?;
    let policy: RcControlPolicy = serde_json::from_value(policy_val.clone())
        .map_err(|e| TailError::value(format!("invalid control policy: {e}")))?;

    let state = RcControllerState {
        id: controller_id,
        revision: 0,
        closed: false,
        specs,
        policy,
        states: IndexMap::new(),
    };
    serde_json::to_value(state).map_err(|e| TailError::runtime(e.to_string()))
}

fn op_rc_controller_bind(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    let resource_id = req_str(payload, "resource_id")?;
    if !ctrl.specs.contains_key(resource_id) {
        return Err(TailError::value(format!(
            "undeclared resource: {resource_id}"
        )));
    }
    if ctrl.closed {
        return Ok(
            json!({ "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))? }),
        );
    }
    let minimum = opt_i64(payload, "minimum").unwrap_or(0);
    let maximum = opt_i64(payload, "maximum").unwrap_or(0);
    let automatic = get_bool(payload, "automatic", true);
    let sample = parse_rc_sample(
        payload
            .get("sample")
            .ok_or_else(|| TailError::value("missing sample"))?,
    )?;
    if !(0 <= minimum && minimum <= sample.capacity && sample.capacity <= maximum) {
        return Err(TailError::value(format!(
            "invalid resource envelope: {resource_id}"
        )));
    }
    let cap = sample.capacity;
    ctrl.states.insert(
        resource_id.to_owned(),
        RcResourceState {
            minimum,
            maximum,
            automatic,
            desired: cap,
            effective: cap,
            reason: "launch".to_owned(),
            status: "applied".to_owned(),
            last_change: None,
            backoff_until: 0.0,
            healthy_samples: 0,
            previous_sample: None,
            previous_time: 0.0,
            completion_rate: 0.0,
            trial: None,
            sample,
        },
    );
    ctrl.revision += 1;
    Ok(json!({
        "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
    }))
}

fn op_rc_controller_apply_samples(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    if ctrl.closed {
        return Ok(json!({
            "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
            "samples": {},
        }));
    }
    let reads = opt_obj(payload, "reads").cloned().unwrap_or_default();
    let mut valid_samples = Map::new();

    for (rid, read_val) in &reads {
        let Some(rstate) = ctrl.states.get_mut(rid) else {
            continue;
        };
        let Some(read_obj) = read_val.as_object() else {
            continue;
        };
        if let Some(err_name) = read_obj.get("error").and_then(Value::as_str) {
            rstate.status = "unavailable".to_owned();
            rstate.reason = err_name.to_owned();
            continue;
        }
        let Some(sample_val) = read_obj.get("sample") else {
            continue;
        };
        let sample = match parse_rc_sample(sample_val) {
            Ok(s) => s,
            Err(_) => {
                rstate.status = "unavailable".to_owned();
                rstate.reason = "ValueError".to_owned();
                continue;
            }
        };
        if sample.capacity.min(sample.used).min(sample.waiting) < 0 {
            rstate.status = "unavailable".to_owned();
            rstate.reason = "ValueError".to_owned();
            continue;
        }
        rstate.effective = sample.capacity;
        if rstate.status != "failed" && rstate.status != "blocked" {
            rstate.status = if sample.used > sample.capacity {
                "draining".to_owned()
            } else if rstate.desired == sample.capacity {
                "applied".to_owned()
            } else {
                "pending".to_owned()
            };
        }
        rstate.sample = sample.clone();
        valid_samples.insert(
            rid.clone(),
            serde_json::to_value(&sample).map_err(|e| TailError::runtime(e.to_string()))?,
        );
    }

    Ok(json!({
        "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
        "samples": Value::Object(valid_samples),
    }))
}

fn op_rc_controller_snapshot(payload: &Value) -> TailResult<Value> {
    let ctrl = parse_rc_state(payload)?;
    let mut resources = Map::new();
    for (key, rstate) in &ctrl.states {
        let spec = &ctrl.specs[key];
        let mut entry = Map::new();
        entry.insert("unit".into(), Value::String(spec.unit.clone()));
        entry.insert("scope".into(), Value::String(spec.scope.clone()));
        entry.insert("desired".into(), json!(rstate.desired));
        entry.insert("effective".into(), json!(rstate.effective));
        entry.insert("minimum".into(), json!(rstate.minimum));
        entry.insert("maximum".into(), json!(rstate.maximum));
        entry.insert("automatic".into(), Value::Bool(rstate.automatic));
        entry.insert("status".into(), Value::String(rstate.status.clone()));
        entry.insert("reason".into(), Value::String(rstate.reason.clone()));
        entry.insert("capacity".into(), json!(rstate.sample.capacity));
        entry.insert("used".into(), json!(rstate.sample.used));
        entry.insert("waiting".into(), json!(rstate.sample.waiting));
        entry.insert("completed".into(), json!(rstate.sample.completed));
        entry.insert("errors".into(), json!(rstate.sample.errors));
        entry.insert("blocked".into(), json!(rstate.sample.blocked));
        entry.insert("pressure".into(), Value::Bool(rstate.sample.pressure));
        entry.insert("ceiling".into(), json!(rstate.sample.ceiling));
        resources.insert(key.clone(), Value::Object(entry));
    }
    Ok(json!({
        "contract_version": "tofu.resource-policy/v1",
        "revision": ctrl.revision,
        "closed": ctrl.closed,
        "active": !ctrl.closed,
        "resources": Value::Object(resources),
    }))
}

fn op_rc_controller_capacity(payload: &Value) -> TailResult<Value> {
    let ctrl = parse_rc_state(payload)?;
    let rid = req_str(payload, "resource_id")?;
    let fallback = opt_i64(payload, "fallback").unwrap_or(0);
    let cap = if ctrl.closed {
        fallback
    } else {
        ctrl.states.get(rid).map_or(fallback, |s| s.effective)
    };
    Ok(json!(cap))
}

fn validate_plan_changes(
    ctrl: &RcControllerState,
    changes_map: &Map<String, Value>,
    revision: Option<i64>,
) -> TailResult<Vec<(String, i64)>> {
    if ctrl.closed || revision.is_some_and(|r| r != ctrl.revision) {
        return Err(TailError::new(
            "ResourceConflict",
            "resource policy revision is no longer current",
        ));
    }
    let mut validated: BTreeMap<String, i64> = BTreeMap::new();
    for (rid, target_val) in changes_map {
        let Some(rstate) = ctrl.states.get(rid) else {
            return Err(TailError::value(format!("resource is not active: {rid}")));
        };
        let mut ceiling = rstate.maximum;
        if let Some(c) = rstate.sample.ceiling {
            ceiling = ceiling.min(c);
        }
        let Some(target) = strict_int(target_val) else {
            return Err(TailError::value(format!(
                "resource target outside capacity: {rid}"
            )));
        };
        if !(rstate.minimum <= target && target <= ceiling) {
            return Err(TailError::value(format!(
                "resource target outside capacity: {rid}"
            )));
        }
        validated.insert(rid.clone(), target);
    }
    Ok(validated.into_iter().collect())
}

fn op_rc_controller_plan(payload: &Value) -> TailResult<Value> {
    let ctrl = parse_rc_state(payload)?;
    let changes_map =
        opt_obj(payload, "changes").ok_or_else(|| TailError::value("missing changes"))?;
    let revision = opt_i64(payload, "revision");
    let reason = opt_str(payload, "reason").unwrap_or("policy");
    let sorted = validate_plan_changes(&ctrl, changes_map, revision)?;
    Ok(json!({
        "revision": ctrl.revision,
        "changes": sorted,
        "reason": reason,
        "controller_id": ctrl.id,
    }))
}

fn spec_depth(specs: &IndexMap<String, RcSpec>, key: &str, visited: &mut HashSet<String>) -> usize {
    if !visited.insert(key.to_owned()) {
        return 0;
    }
    let max_dep = specs
        .get(key)
        .map(|s| {
            s.dependencies
                .iter()
                .map(|d| spec_depth(specs, d, visited))
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    visited.remove(key);
    1 + max_dep
}

fn op_rc_controller_begin_apply(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    let plan = opt_obj(payload, "plan").ok_or_else(|| TailError::value("missing plan"))?;
    let plan_cid = plan
        .get("controller_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if plan_cid != ctrl.id {
        return Err(TailError::new(
            "ResourceConflict",
            "resource plan belongs to another controller",
        ));
    }
    let plan_rev = plan.get("revision").and_then(as_i64_loose);
    let mut changes_map = Map::new();
    if let Some(arr) = plan.get("changes").and_then(Value::as_array) {
        for pair in arr {
            if let Some(items) = pair.as_array() {
                if items.len() == 2 {
                    if let Some(k) = items[0].as_str() {
                        changes_map.insert(k.to_owned(), items[1].clone());
                    }
                }
            }
        }
    }
    let validated = validate_plan_changes(&ctrl, &changes_map, plan_rev)?;

    let mut depths: HashMap<String, usize> = HashMap::new();
    for (k, _) in &validated {
        let mut visited = HashSet::new();
        depths.insert(k.clone(), spec_depth(&ctrl.specs, k, &mut visited));
    }

    let mut shrinking: Vec<(String, i64)> = Vec::new();
    let mut growing: Vec<(String, i64)> = Vec::new();
    for (k, target) in &validated {
        if *target < ctrl.states[k].effective {
            shrinking.push((k.clone(), *target));
        } else {
            growing.push((k.clone(), *target));
        }
    }
    shrinking.sort_by(|a, b| depths[&b.0].cmp(&depths[&a.0]));
    growing.sort_by(|a, b| depths[&a.0].cmp(&depths[&b.0]));

    ctrl.revision += 1;
    for (k, target) in &validated {
        if let Some(st) = ctrl.states.get_mut(k) {
            st.desired = *target;
            st.status = "pending".to_owned();
        }
    }

    let mut order: Vec<Value> = Vec::with_capacity(shrinking.len() + growing.len());
    for (k, target) in shrinking {
        order.push(json!({ "key": k, "target": target, "growing": false }));
    }
    for (k, target) in growing {
        order.push(json!({ "key": k, "target": target, "growing": true }));
    }

    Ok(json!({
        "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
        "order": order,
    }))
}

fn op_rc_controller_apply_step(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    let phase = req_str(payload, "phase")?;
    let key = req_str(payload, "key")?;

    match phase {
        "check" => {
            let growing = get_bool(payload, "growing", false);
            let failed_set: HashSet<&str> = opt_arr(payload, "failed")
                .unwrap_or(&[])
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let blocked = growing
                && ctrl.specs.get(key).is_some_and(|spec| {
                    spec.dependencies.iter().any(|dep| {
                        failed_set.contains(dep.as_str())
                            || ctrl.states.get(dep).is_some_and(|st| {
                                matches!(st.status.as_str(), "failed" | "blocked" | "unavailable")
                            })
                    })
                });
            if blocked {
                if let Some(st) = ctrl.states.get_mut(key) {
                    st.status = "blocked".to_owned();
                    st.reason = "dependency_unavailable".to_owned();
                }
            }
            Ok(json!({
                "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
                "blocked": blocked,
                "failed": blocked,
            }))
        }
        "finish" => {
            let target = opt_i64(payload, "target").unwrap_or(0);
            let reason = opt_str(payload, "reason").unwrap_or("policy");
            let now = opt_f64(payload, "now").unwrap_or(0.0);
            let err_opt = opt_str(payload, "error");
            let cooldown = ctrl.policy.cooldown_seconds;

            let failed = if let Some(err_name) = err_opt {
                if let Some(st) = ctrl.states.get_mut(key) {
                    st.status = "failed".to_owned();
                    st.reason = err_name.to_owned();
                    st.backoff_until = now + cooldown;
                }
                true
            } else {
                let ack = parse_rc_sample(
                    payload
                        .get("acknowledged")
                        .ok_or_else(|| TailError::value("missing acknowledged sample"))?,
                )?;
                if ack.capacity != target {
                    if let Some(st) = ctrl.states.get_mut(key) {
                        st.status = "failed".to_owned();
                        st.reason = "RuntimeError".to_owned();
                        st.backoff_until = now + cooldown;
                    }
                    true
                } else {
                    if let Some(st) = ctrl.states.get_mut(key) {
                        st.effective = ack.capacity;
                        st.reason = reason.to_owned();
                        st.status = if ack.used > ack.capacity {
                            "draining".to_owned()
                        } else {
                            "applied".to_owned()
                        };
                        st.sample = ack;
                        st.last_change = Some(now);
                        st.healthy_samples = 0;
                    }
                    false
                }
            };

            Ok(json!({
                "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
                "blocked": false,
                "failed": failed,
            }))
        }
        other => Err(TailError::value(format!(
            "unknown apply step phase: {other}"
        ))),
    }
}

fn op_rc_controller_tick(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    let samples_obj = opt_obj(payload, "samples").cloned().unwrap_or_default();
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let mut samples: IndexMap<String, RcSample> = IndexMap::new();
    for (k, v) in &samples_obj {
        samples.insert(k.clone(), parse_rc_sample(v)?);
    }

    let policy = ctrl.policy.clone();
    let mut changes = Map::new();
    let mut reasons: BTreeSet<String> = BTreeSet::new();

    // Snapshot immutable view of statuses for downstream dependency check.
    let status_snapshot: HashMap<String, String> = ctrl
        .states
        .iter()
        .map(|(k, st)| (k.clone(), st.status.clone()))
        .collect();

    for (key, sample) in &samples {
        let Some(rstate) = ctrl.states.get_mut(key) else {
            continue;
        };
        let previous = rstate.previous_sample.clone();
        let elapsed = now - rstate.previous_time;
        let successful = (sample.completed - sample.errors).max(0);
        let previous_successful = previous
            .as_ref()
            .map_or(0, |p| (p.completed - p.errors).max(0));
        let completed = if previous.is_some() {
            (successful - previous_successful).max(0)
        } else {
            0
        };
        let errors_increased = previous.as_ref().is_some_and(|p| sample.errors > p.errors);
        if previous.is_some() && elapsed > 0.0 && completed > 0 {
            let rate = completed as f64 / elapsed;
            rstate.completion_rate = if rstate.completion_rate == 0.0 {
                rate
            } else {
                rstate.completion_rate * 0.75 + rate * 0.25
            };
        }
        let blocked = previous
            .as_ref()
            .map_or(0, |p| (sample.blocked - p.blocked).max(0));
        rstate.previous_sample = Some(sample.clone());
        rstate.previous_time = now;

        if !rstate.automatic || rstate.status == "unavailable" {
            continue;
        }
        if rstate.status == "failed" || rstate.status == "blocked" {
            let ceiling = effective_tick_ceiling(rstate.maximum, sample.ceiling);
            if now >= rstate.backoff_until
                && rstate.minimum <= rstate.desired
                && rstate.desired <= ceiling
            {
                changes.insert(key.clone(), json!(rstate.desired));
                reasons.insert("resize_retry".to_owned());
            }
            continue;
        }
        let downstream_busy = ctrl.specs.get(key).is_some_and(|spec| {
            spec.dependencies.iter().any(|dep| {
                status_snapshot.get(dep).is_some_and(|st| {
                    matches!(st.as_str(), "failed" | "blocked" | "unavailable")
                        || samples
                            .get(dep)
                            .is_some_and(|ds| ds.pressure || ds.waiting != 0)
                })
            })
        });
        let demand = sample.waiting > 0 || blocked > 0;
        if let Some(trial) = rstate.trial.clone() {
            if now - trial.started >= policy.evaluation_seconds {
                let trial_completed = successful - trial.start_completed;
                rstate.trial = None;
                let dt = now - trial.started;
                if demand
                    && trial_completed >= 4
                    && trial.baseline_rate > 0.0
                    && dt > 0.0
                    && (trial_completed as f64 / dt) <= trial.baseline_rate
                {
                    let ceiling = effective_tick_ceiling(rstate.maximum, sample.ceiling);
                    let target = trial
                        .before
                        .min(rstate.maximum)
                        .min(ceiling)
                        .max(rstate.minimum);
                    changes.insert(key.clone(), json!(target));
                    rstate.backoff_until = now + policy.stagnation_backoff_seconds;
                    reasons.insert("no_completion_gain".to_owned());
                    continue;
                }
            }
        }
        let in_cooldown = rstate
            .last_change
            .is_some_and(|lc| now - lc < policy.cooldown_seconds);
        if rstate.trial.is_some()
            || now < rstate.backoff_until
            || errors_increased
            || sample.pressure
            || downstream_busy
            || !demand
            || in_cooldown
        {
            rstate.healthy_samples = 0;
            continue;
        }
        rstate.healthy_samples += 1;
        if rstate.healthy_samples < policy.healthy_samples_before_growth {
            continue;
        }
        let ceiling = effective_tick_ceiling(rstate.maximum, sample.ceiling);
        let increment = ((sample.capacity as f64 * policy.growth_fraction).ceil() as i64).max(1);
        let target = ceiling.min(sample.capacity.saturating_add(increment));
        if target > sample.capacity {
            rstate.trial = Some(RcTrial {
                before: sample.capacity,
                baseline_rate: rstate.completion_rate,
                start_completed: successful,
                started: now,
            });
            changes.insert(key.clone(), json!(target));
            reasons.insert("queued_work".to_owned());
        }
    }

    let reason_str = reasons.into_iter().collect::<Vec<_>>().join(",");
    Ok(json!({
        "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
        "changes": Value::Object(changes),
        "reason": reason_str,
    }))
}

fn op_rc_controller_close(payload: &Value) -> TailResult<Value> {
    let mut ctrl = parse_rc_state(payload)?;
    ctrl.closed = true;
    ctrl.revision += 1;
    ctrl.states.clear();
    Ok(json!({
        "state": serde_json::to_value(ctrl).map_err(|e| TailError::runtime(e.to_string()))?,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 6: desktop_wire
// ═══════════════════════════════════════════════════════════════════════════

const PYTHON_QUOTE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn pairing_error(code: &str) -> TailError {
    TailError::new("PairingInputError", format!("pairing_input:{code}"))
        .with_field("code", Value::String(code.to_owned()))
}

fn op_dw_bridge_policy(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing bridge contract"))?;
    match req_str(payload, "op")? {
        "protocol_version" => contract
            .get("x-protocol-version")
            .cloned()
            .ok_or_else(|| TailError::key("x-protocol-version")),
        "limit" => {
            let name = req_str(payload, "name")?;
            contract
                .get("x-resource-limits")
                .and_then(Value::as_object)
                .and_then(|m| m.get(name))
                .cloned()
                .ok_or_else(|| TailError::key(name))
        }
        other => Err(TailError::value(format!(
            "unknown bridge_policy op: {other}"
        ))),
    }
}

fn op_dw_resolve_process_agent_token(payload: &Value) -> TailResult<Value> {
    let raw = py_strip(get_str(payload, "raw"));
    let env_name = opt_str(payload, "env_name").unwrap_or("TOFU_DESKTOP_AGENT_TOKEN");
    let token = if !raw.is_empty() {
        raw.to_owned()
    } else {
        let entropy_hex = req_str(payload, "entropy_hex")?;
        let bytes = hex::decode(entropy_hex)
            .map_err(|e| TailError::value(format!("invalid entropy hex: {e}")))?;
        URL_SAFE_NO_PAD.encode(&bytes)
    };
    let mut child_env = Map::new();
    child_env.insert(env_name.to_owned(), Value::String(token.clone()));
    Ok(json!({
        "token": token,
        "child_env": Value::Object(child_env),
    }))
}

fn contract_tier_order(contract: &Map<String, Value>) -> TailResult<Vec<String>> {
    contract
        .get("x-permission-tiers")
        .and_then(Value::as_object)
        .and_then(|t| t.get("order"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .ok_or_else(|| TailError::key("x-permission-tiers.order"))
}

fn contract_default_tiers(contract: &Map<String, Value>) -> TailResult<Map<String, Value>> {
    contract
        .get("x-permission-tiers")
        .and_then(Value::as_object)
        .and_then(|t| t.get("default"))
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| TailError::key("x-permission-tiers.default"))
}

fn contract_required_tier(
    contract: &Map<String, Value>,
    cmd_type: &str,
    params: Option<&Map<String, Value>>,
) -> Option<String> {
    if let Some(rule) = contract
        .get("x-command-param-tiers")
        .and_then(Value::as_object)
        .and_then(|m| m.get(cmd_type))
        .and_then(Value::as_object)
    {
        if let Some(p_map) = params {
            let param_name = rule.get("param").and_then(Value::as_str).unwrap_or("");
            let param_val = match p_map.get(param_name) {
                None | Some(Value::Null) => String::new(),
                Some(v) if !py_truthy(v) => String::new(),
                Some(v) => py_str(v),
            };
            if let Some(tier) = rule
                .get("values")
                .and_then(Value::as_object)
                .and_then(|vals| vals.get(&param_val))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(tier.to_owned());
            }
        }
    }
    contract
        .get("x-command-tiers")
        .and_then(Value::as_object)
        .and_then(|m| m.get(cmd_type))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn op_dw_tier_info(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing node contract"))?;
    match req_str(payload, "op")? {
        "order" => Ok(json!(contract_tier_order(contract)?)),
        "default" => Ok(Value::Object(contract_default_tiers(contract)?)),
        "required" => {
            let cmd_type = get_str(payload, "cmd_type");
            let params = opt_obj(payload, "params");
            Ok(match contract_required_tier(contract, cmd_type, params) {
                Some(t) => Value::String(t),
                None => Value::Null,
            })
        }
        "granted" => {
            let caps = opt_obj(payload, "capabilities");
            let mut tiers = contract_default_tiers(contract)?;
            for tier in contract_tier_order(contract)? {
                if tier != "read" {
                    let granted = caps.and_then(|c| c.get(&tier)).is_some_and(py_truthy);
                    tiers.insert(tier, Value::Bool(granted));
                }
            }
            Ok(Value::Object(tiers))
        }
        "from_permissions" => {
            let perms = opt_obj(payload, "permissions");
            let keys = contract
                .get("x-permission-tiers")
                .and_then(Value::as_object)
                .and_then(|t| t.get("permission_keys"))
                .and_then(Value::as_object)
                .ok_or_else(|| TailError::key("permission_keys"))?;
            let mut tiers = contract_default_tiers(contract)?;
            for (tier, key_val) in keys {
                let key = key_val.as_str().unwrap_or("");
                let allowed = perms.and_then(|p| p.get(key)).is_some_and(py_truthy);
                tiers.insert(tier.clone(), Value::Bool(allowed));
            }
            Ok(Value::Object(tiers))
        }
        "refusal" => {
            let cmd_type = get_str(payload, "cmd_type");
            let params = opt_obj(payload, "params");
            let tiers = opt_obj(payload, "tiers");
            let node_label = opt_str(payload, "node_label").unwrap_or("this device");
            let Some(tier) = contract_required_tier(contract, cmd_type, params) else {
                return Ok(Value::String(format!("Unknown command: {cmd_type}")));
            };
            if tier == "control" || tiers.and_then(|t| t.get(&tier)).is_some_and(py_truthy) {
                return Ok(Value::Null);
            }
            Ok(Value::String(format!(
                "{cmd_type} needs the {tier} permission, which {node_label} has not granted. The owner can enable it in the Tofu desktop app under Permissions."
            )))
        }
        "permission_flags" => {
            let perms = opt_obj(payload, "permissions");
            let keys = contract
                .get("x-permission-tiers")
                .and_then(Value::as_object)
                .and_then(|t| t.get("permission_keys"))
                .and_then(Value::as_object)
                .ok_or_else(|| TailError::key("permission_keys"))?;
            let mut flags: Vec<String> = Vec::new();
            for tier in contract_tier_order(contract)? {
                if let Some(key) = keys.get(&tier).and_then(Value::as_str) {
                    if !key.is_empty() && perms.and_then(|p| p.get(key)).is_some_and(py_truthy) {
                        flags.push(format!("--allow-{}", tier.replace('_', "-")));
                    }
                }
            }
            Ok(json!(flags))
        }
        other => Err(TailError::value(format!("unknown tier_info op: {other}"))),
    }
}

fn normalize_http_base(value: &str) -> TailResult<String> {
    let raw = py_strip(value);
    let Some((scheme_raw, after_scheme)) = raw.split_once("://") else {
        return Err(pairing_error("bad_url"));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(pairing_error("bad_url"));
    }
    let netloc_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let netloc = &after_scheme[..netloc_end];
    if netloc.is_empty() || netloc.contains('@') || netloc.chars().any(char::is_whitespace) {
        return Err(pairing_error("bad_url"));
    }
    let rest = &after_scheme[netloc_end..];
    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let raw_path = &rest[..path_end];

    let candidate = format!("{scheme}://{netloc}{raw_path}");
    let parsed = Url::parse(&candidate).map_err(|_| pairing_error("bad_url"))?;
    if parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(pairing_error("bad_url"));
    }
    Ok(format!(
        "{scheme}://{netloc}{}",
        raw_path.trim_end_matches('/')
    ))
}

fn op_dw_http_base(payload: &Value) -> TailResult<Value> {
    let value = get_str(payload, "value");
    Ok(Value::String(normalize_http_base(value)?))
}

fn op_dw_build_pairing_link(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing node contract"))?;
    let pairing = contract
        .get("x-pairing")
        .and_then(Value::as_object)
        .ok_or_else(|| TailError::key("x-pairing"))?;
    let fragment_key = pairing
        .get("fragment_key")
        .and_then(Value::as_str)
        .unwrap_or("tofu-pair");
    let via_key = pairing
        .get("via_key")
        .and_then(Value::as_str)
        .unwrap_or("via");

    let server_url = get_str(payload, "server_url");
    let secret = get_str(payload, "secret");
    let base = normalize_http_base(server_url)?;
    let mut fragment = format!(
        "{fragment_key}={}",
        utf8_percent_encode(secret, PYTHON_QUOTE_SET)
    );
    for v in opt_arr(payload, "via").unwrap_or(&[]) {
        if let Some(url) = v.as_str() {
            let normalized = normalize_http_base(url)?;
            if normalized != base {
                fragment.push('&');
                fragment.push_str(via_key);
                fragment.push('=');
                fragment.push_str(&utf8_percent_encode(&normalized, PYTHON_QUOTE_SET).to_string());
            }
        }
    }
    Ok(Value::String(format!("{base}/#{fragment}")))
}

fn decode_qsl_component(raw: &str) -> String {
    let plus_replaced = raw.replace('+', " ");
    percent_decode_str(&plus_replaced)
        .decode_utf8_lossy()
        .into_owned()
}

fn parse_qsl_keep_blank(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for seg in query.split('&') {
        if seg.is_empty() {
            continue;
        }
        match seg.split_once('=') {
            Some((k, v)) => out.push((decode_qsl_component(k), decode_qsl_component(v))),
            None => out.push((decode_qsl_component(seg), String::new())),
        }
    }
    out
}

fn parse_pairing_link_impl(contract: &Map<String, Value>, text: &str) -> TailResult<Value> {
    let pairing = contract
        .get("x-pairing")
        .and_then(Value::as_object)
        .ok_or_else(|| TailError::key("x-pairing"))?;
    let fragment_key = pairing
        .get("fragment_key")
        .and_then(Value::as_str)
        .unwrap_or("tofu-pair");
    let via_key = pairing
        .get("via_key")
        .and_then(Value::as_str)
        .unwrap_or("via");

    let raw = py_strip(text);
    let Some((head, fragment)) = raw.split_once('#') else {
        return Err(pairing_error("not_a_pairing_link"));
    };
    let normalized_frag = fragment.replace('?', "&");
    let fields = parse_qsl_keep_blank(normalized_frag.trim_start_matches('/'));
    let secrets: Vec<&str> = fields
        .iter()
        .filter(|(k, _)| k.rsplit('/').next().unwrap_or("") == fragment_key)
        .map(|(_, v)| v.as_str())
        .collect();
    if secrets.len() != 1 {
        return Err(pairing_error("not_a_pairing_link"));
    }
    let secret = py_strip(secrets[0]);
    let secret_len = secret.chars().count();
    if !(6..=64).contains(&secret_len)
        || !secret
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err(pairing_error("bad_secret"));
    }
    let base = normalize_http_base(head)?;
    let mut candidates: Vec<String> = Vec::new();
    for (k, v) in &fields {
        if k == via_key {
            let url = normalize_http_base(v)?;
            if !candidates.contains(&url) {
                candidates.push(url);
            }
        }
    }
    if !candidates.contains(&base) {
        candidates.push(base.clone());
    }
    candidates.truncate(8);
    Ok(json!({
        "server_url": base,
        "secret": secret,
        "candidates": candidates,
    }))
}

fn op_dw_parse_pairing_link(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing node contract"))?;
    let text = get_str(payload, "text");
    parse_pairing_link_impl(contract, text)
}

fn op_dw_fingerprint(payload: &Value) -> TailResult<Value> {
    let node_id = get_str(payload, "node_id");
    let credential_id = get_str(payload, "credential_id");
    let material = format!("tofu-node-fingerprint/v1\0{node_id}\0{credential_id}");
    let digest = hex::encode_upper(Sha256::digest(material.as_bytes()));
    Ok(Value::String(format!("{}-{}", &digest[..4], &digest[4..8])))
}

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn op_dw_headless_join_command(payload: &Value) -> TailResult<Value> {
    let link = get_str(payload, "link");
    Ok(Value::String(format!(
        "python -m lib.desktop_agent --join {}",
        shlex_quote(link)
    )))
}

fn op_dw_parse_join_input(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing node contract"))?;
    let pairing = contract
        .get("x-pairing")
        .and_then(Value::as_object)
        .ok_or_else(|| TailError::key("x-pairing"))?;
    let fragment_key = pairing
        .get("fragment_key")
        .and_then(Value::as_str)
        .unwrap_or("tofu-pair");
    let digits = pairing
        .get("short_code_digits")
        .and_then(as_i64_loose)
        .unwrap_or(6) as usize;

    let raw = py_strip(get_str(payload, "text"));
    let marker = format!("{fragment_key}=");
    if raw.contains('#') && raw.contains(&marker) {
        let mut parsed = parse_pairing_link_impl(contract, raw)?;
        if let Some(obj) = parsed.as_object_mut() {
            obj.insert("kind".into(), Value::String("pairing_link".to_owned()));
        }
        return Ok(parsed);
    }
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() == 2 {
        let base = normalize_http_base(parts[0])?;
        let secret = py_strip(parts[1]);
        if secret.chars().count() == digits && secret.chars().all(|c| c.is_ascii_digit()) {
            return Ok(json!({
                "kind": "pairing_link",
                "server_url": base,
                "secret": secret,
                "candidates": [base],
            }));
        }
        return Ok(json!({
            "kind": "legacy_connect_line",
            "server_url": base,
            "secret": secret,
        }));
    }
    if parts.len() < 2 {
        return Err(pairing_error("missing_parts"));
    }
    Err(pairing_error("too_many_parts"))
}

fn compute_attachment_id(url: &str) -> TailResult<String> {
    let base = normalize_http_base(url)?;
    let digest = hex::encode(Sha256::digest(base.as_bytes()));
    Ok(digest[..12].to_owned())
}

fn op_dw_attachment_id(payload: &Value) -> TailResult<Value> {
    let url = get_str(payload, "url");
    Ok(Value::String(compute_attachment_id(url)?))
}

fn op_dw_migrate_attachments(payload: &Value) -> TailResult<Value> {
    let contract =
        opt_obj(payload, "contract").ok_or_else(|| TailError::value("missing node contract"))?;
    let cfg = opt_obj(payload, "cfg").cloned().unwrap_or_default();
    let keys = contract
        .get("x-migration")
        .and_then(Value::as_object)
        .ok_or_else(|| TailError::key("x-migration"))?;
    let legacy_key = keys
        .get("legacy_remote_server_key")
        .and_then(Value::as_str)
        .unwrap_or("remote_server");
    let attachments_key = keys
        .get("attachments_key")
        .and_then(Value::as_str)
        .unwrap_or("attachments");

    let mut changed = false;
    let mut updates = Map::new();

    let mut attachments: Vec<Value> = match cfg.get(attachments_key) {
        Some(Value::Array(arr)) => arr.clone(),
        _ => {
            changed = true;
            Vec::new()
        }
    };

    if let Some(Value::Object(legacy)) = cfg.get(legacy_key) {
        let leg_url = py_strip(legacy.get("url").and_then(Value::as_str).unwrap_or(""));
        let leg_secret = py_strip(legacy.get("secret").and_then(Value::as_str).unwrap_or(""));
        if !leg_url.is_empty() && !leg_secret.is_empty() {
            if let Ok(url) = normalize_http_base(leg_url) {
                let exists = attachments.iter().any(|a| {
                    a.as_object()
                        .and_then(|o| o.get("url"))
                        .and_then(Value::as_str)
                        == Some(url.as_str())
                });
                if !exists {
                    let candidates: Vec<Value> = cfg
                        .get("attach_candidates")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter(|v| v.is_string()).cloned().collect())
                        .unwrap_or_default();
                    let att_id = compute_attachment_id(&url)?;
                    attachments.push(json!({
                        "id": att_id,
                        "url": url,
                        "secret": leg_secret,
                        "candidates": candidates,
                        "label": url,
                        "state": "active",
                    }));
                }
            }
            updates.insert(legacy_key.to_owned(), json!({}));
            changed = true;
        }
    }

    if changed {
        updates.insert(attachments_key.to_owned(), Value::Array(attachments));
    }

    Ok(json!({
        "changed": changed,
        "updates": Value::Object(updates),
    }))
}

fn op_dw_node_binary_names(payload: &Value) -> TailResult<Value> {
    let is_windows = get_bool(payload, "is_windows", false);
    let include_umbrella = get_bool(payload, "include_umbrella", false);
    let names: Vec<&str> = match (is_windows, include_umbrella) {
        (true, false) => vec!["tofu-node.exe"],
        (false, false) => vec!["tofu-node"],
        (true, true) => vec!["tofu-node.exe", "tofu.exe"],
        (false, true) => vec!["tofu-node", "tofu"],
    };
    Ok(json!(names))
}

fn op_dw_build_node_command(payload: &Value) -> TailResult<Value> {
    let resolved = req_str(payload, "resolved")?;
    let args: Vec<String> = opt_arr(payload, "args")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let filename = resolved.rsplit(['/', '\\']).next().unwrap_or(resolved);
    let stem = filename
        .rsplit_once('.')
        .map_or(filename, |(s, _)| if s.is_empty() { filename } else { s });
    let mut cmd = Vec::with_capacity(args.len() + 2);
    cmd.push(resolved.to_owned());
    if stem.eq_ignore_ascii_case("tofu") {
        cmd.push("node".to_owned());
    }
    cmd.extend(args);
    Ok(json!(cmd))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Unit Tests
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, payload: Value) -> TailResult<Value> {
        let mut st = State::default();
        dispatch(&mut st, op, &payload).expect("op should be registered")
    }

    #[test]
    fn op_names_unique_prefixed_and_dispatched() {
        let allowed = [
            "app.",
            "presence.",
            "cross_dc.",
            "server_boot.",
            "resource_control.",
            "desktop_wire.",
        ];
        let mut seen = HashSet::new();
        let mut st = State::default();
        for &op in OP_NAMES {
            assert!(seen.insert(op), "duplicate op: {op}");
            assert!(
                allowed.iter().any(|p| op.starts_with(p)),
                "unexpected prefix: {op}"
            );
            assert!(
                dispatch(&mut st, op, &json!({})).is_some(),
                "OP_NAMES entry missing from dispatch: {op}"
            );
        }
        assert!(dispatch(&mut st, "nonexistent.op", &json!({})).is_none());
    }

    #[test]
    fn app_assembly_and_lifecycle_work() {
        let init = call("app.lifecycle_init_state", json!({})).unwrap();
        assert_eq!(init["status"], "created");

        let reg = call(
            "app.lifecycle_register_handler",
            json!({ "existing": ["a"], "name": null, "module": "m", "qualname": "fn", "repr": "r" }),
        )
        .unwrap();
        assert_eq!(reg["added"], true);
        assert_eq!(reg["resolved_name"], "m.fn");

        let dup = call(
            "app.lifecycle_register_handler",
            json!({ "existing": ["m.fn"], "name": "m.fn", "module": "", "qualname": "", "repr": "" }),
        )
        .unwrap();
        assert_eq!(dup["added"], false);

        let err = call(
            "app.assembly_validate",
            json!({
                "native_token_count_is_bool": false,
                "native_token_count": false,
                "has_native_image": false,
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("boolean"));

        let ok = call(
            "app.assembly_validate",
            json!({
                "native_token_count_is_bool": true,
                "native_token_count": false,
                "has_native_image": false,
                "discover_plugins_env": " YES ",
            }),
        )
        .unwrap();
        assert_eq!(ok["discover_plugins"], true);
    }

    #[test]
    fn presence_overlap_and_sweep_work() {
        assert_eq!(
            call("presence.validate_owner_id", json!({ "user_id": 7 })).unwrap(),
            json!(7)
        );
        assert!(call("presence.validate_owner_id", json!({ "user_id": true })).is_err());
        assert!(call("presence.validate_owner_id", json!({ "user_id": 0 })).is_err());

        let overlaps = call(
            "presence.detect_overlaps",
            json!({
                "peers": [
                    { "convId": "c1", "agentId": "a1", "parentTitle": "P", "files": ["x.py"] },
                    { "convId": "c1", "agentId": "a2", "parentTitle": "P", "files": ["x.py"] },
                ],
                "exclude_key": "c1#a2"
            }),
        )
        .unwrap();
        let arr = overlaps.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["peers"], json!(["c1#a1", "c1#a2"]));
        assert_eq!(
            arr[0]["message"],
            "a1 (in P) and a2 (in P) are concurrently editing x.py"
        );

        let swept = call(
            "presence.sweep",
            json!({
                "scopes": [{
                    "owner": 17,
                    "root": "/proj",
                    "peers": {
                        "stale": { "convId": "stale", "agentId": "", "lastBeatTs": 0 },
                        "idle": { "convId": "idle", "agentId": "", "lastBeatTs": 100_000 },
                    }
                }],
                "now": 200.0
            }),
        )
        .unwrap();
        assert_eq!(swept["reaped"], 1);
        assert_eq!(swept["transitions"].as_array().unwrap().len(), 1);
        assert_eq!(swept["departed"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn cross_dc_parsing_and_classification_work() {
        let clusters = call(
            "cross_dc.parse_cluster_mounts",
            json!({ "raw": "c1:/mnt/a, c1:/mnt/a, c2:/mnt/a/deep" }),
        )
        .unwrap();
        assert_eq!(clusters["c1"], json!(["/mnt/a"]));

        let idx = call("cross_dc.build_path_index", json!({ "clusters": clusters })).unwrap();
        let keys: Vec<&str> = idx
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["/mnt/a/deep/", "/mnt/a/"]);

        let classified = call(
            "cross_dc.classify_path",
            json!({
                "abs_path": "/mnt/a/deep/file.py",
                "path_to_cluster": idx,
                "clusters": { "c2": { "paths": ["/mnt/a/deep"], "latency_s": 0.045 } },
                "local_clusters": ["c1"],
                "local_idc": "bj",
                "slow_threshold_s": 0.010,
                "very_slow_threshold_s": 0.030,
                "slow_timeout_multiplier": 3,
                "very_slow_timeout_multiplier": 5,
            }),
        )
        .unwrap();
        assert_eq!(classified["cluster"], "c2");
        assert_eq!(classified["is_cross_dc"], true);
        assert_eq!(classified["latency_class"], "very_slow");
        assert_eq!(classified["timeout_multiplier"], 5);
        assert!(classified["warning"].as_str().unwrap().contains("45ms"));
    }

    #[test]
    fn server_boot_exposure_and_lock_work() {
        assert_eq!(
            call("server_boot.loopback_host", json!({ "host": "127.0.0.2" })).unwrap(),
            json!(true)
        );
        assert_eq!(
            call("server_boot.loopback_host", json!({ "host": "[::1]" })).unwrap(),
            json!(true)
        );
        assert_eq!(
            call(
                "server_boot.loopback_host",
                json!({ "host": "::ffff:127.0.0.1" })
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            call("server_boot.loopback_host", json!({ "host": "0.0.0.0" })).unwrap(),
            json!(false)
        );

        let bind = call(
            "server_boot.check_network_bind",
            json!({ "host": "0.0.0.0", "auth_mode": "open" }),
        )
        .unwrap();
        assert_eq!(bind["allowed"], false);
        assert!(bind["message"]
            .as_str()
            .unwrap()
            .contains("refusing to serve auth mode 'open' (no credential) on '0.0.0.0'"));

        let parsed = call(
            "server_boot.parse_lock_entry",
            json!({ "line": "4321@h1\n" }),
        )
        .unwrap();
        assert_eq!(parsed, json!({ "pid": 4321, "host": "h1" }));

        let wedge = call(
            "server_boot.eval_wedge_age",
            json!({
                "raw_heartbeat": "{\"pid\": 777, \"ts\": 9910.0, \"phase\": \"serving\"}",
                "pid": 777,
                "now": 10000.0,
                "loop_env": "",
                "boot_env": "",
            }),
        )
        .unwrap();
        assert_eq!(wedge, json!(90.0));
    }

    #[test]
    fn resource_control_growth_and_stagnation_work() {
        let mut st = call(
            "resource_control.controller_init",
            json!({
                "controller_id": "cid-1",
                "resources": [
                    { "id": "execution.root", "unit": "count", "scope": "process", "dependencies": ["model.requests"] },
                    { "id": "model.requests", "unit": "count", "scope": "process", "dependencies": [] },
                ],
                "control": {
                    "sample_seconds": 5,
                    "healthy_samples_before_growth": 2,
                    "cooldown_seconds": 15,
                    "evaluation_seconds": 30,
                    "stagnation_backoff_seconds": 60,
                    "growth_fraction": 0.25,
                }
            }),
        )
        .unwrap();

        st = call(
            "resource_control.controller_bind",
            json!({
                "state": st,
                "resource_id": "execution.root",
                "minimum": 1,
                "maximum": 32,
                "automatic": true,
                "sample": { "capacity": 2, "waiting": 3 }
            }),
        )
        .unwrap()["state"]
            .clone();

        let t1 = call(
            "resource_control.controller_tick",
            json!({
                "state": st,
                "samples": { "execution.root": { "capacity": 2, "waiting": 3 } },
                "now": 0.0
            }),
        )
        .unwrap();
        assert_eq!(t1["changes"], json!({}));

        let t2 = call(
            "resource_control.controller_tick",
            json!({
                "state": t1["state"],
                "samples": { "execution.root": { "capacity": 2, "waiting": 3 } },
                "now": 5.0
            }),
        )
        .unwrap();
        assert_eq!(t2["changes"], json!({ "execution.root": 3 }));
        assert_eq!(t2["reason"], "queued_work");
    }

    #[test]
    fn desktop_wire_pairing_and_fingerprint_work() {
        let contract = json!({
            "x-pairing": {
                "fragment_key": "tofu-pair",
                "via_key": "via",
                "short_code_digits": 6
            },
            "x-permission-tiers": {
                "order": ["read", "write", "exec"],
                "default": { "read": true, "write": false, "exec": false },
                "permission_keys": { "write": "allow_write", "exec": "allow_exec" }
            },
            "x-command-tiers": { "desktop_list_files": "read", "desktop_run_command": "exec" },
            "x-command-param-tiers": {
                "desktop_system_info": { "param": "type", "values": { "kill": "exec" } }
            },
            "x-migration": {
                "legacy_remote_server_key": "remote_server",
                "attachments_key": "attachments"
            }
        });
        let link = call(
            "desktop_wire.build_pairing_link",
            json!({
                "contract": contract,
                "server_url": "https://h.example/proxy/15000/",
                "secret": "sec_123",
                "via": ["http://10.0.0.5:15000", "https://h.example/proxy/15000"]
            }),
        )
        .unwrap();
        let parsed = call(
            "desktop_wire.parse_pairing_link",
            json!({ "contract": contract, "text": link }),
        )
        .unwrap();
        assert_eq!(parsed["server_url"], "https://h.example/proxy/15000");
        assert_eq!(parsed["secret"], "sec_123");
        assert_eq!(
            parsed["candidates"],
            json!(["http://10.0.0.5:15000", "https://h.example/proxy/15000"])
        );

        let fp = call(
            "desktop_wire.fingerprint",
            json!({ "node_id": "n1", "credential_id": "cred-1" }),
        )
        .unwrap();
        assert_eq!(fp.as_str().unwrap().len(), 9);
        assert_eq!(&fp.as_str().unwrap()[4..5], "-");

        let bad = call(
            "desktop_wire.parse_pairing_link",
            json!({ "contract": contract, "text": "https://u:p@h.example/#tofu-pair=abcdef" }),
        )
        .unwrap_err();
        assert_eq!(bad.error_type, "PairingInputError");
        assert_eq!(bad.extra.get("code"), Some(&json!("bad_url")));
    }

    #[test]
    fn app_plugin_and_asgi_and_permission_ops_work() {
        assert_eq!(
            call("app.plugin_plan", json!({ "kind": "blueprints" })).unwrap()["group"],
            "tofu.blueprints"
        );
        let log = call(
            "app.plugin_format_log",
            json!({ "kind": "blueprints", "group": "tofu.blueprints", "name": "p1", "ok": true, "count": 2 }),
        )
        .unwrap();
        assert_eq!(log["level"], "info");
        assert_eq!(
            log["message"],
            "[PluginRegistry] loaded 2 blueprint(s) from 'p1'"
        );

        let perm = call(
            "app.permission_error_descriptor",
            json!({ "path": "/api/v4/foo", "detail": "", "is_v4": true }),
        )
        .unwrap();
        assert_eq!(perm["status"], 403);
        assert_eq!(perm["code"], "permission_denied");
        assert_eq!(perm["detail"], "This principal cannot access the resource.");

        let cls = call(
            "app.asgi_classify_outcomes",
            json!({ "outcomes": ["peer_disconnected", "cancelled", "error"], "cleanup": false }),
        )
        .unwrap();
        assert_eq!(cls["debug_count"], 1);
        assert_eq!(cls["reraise_index"], 2);
    }

    #[test]
    fn presence_lifecycle_and_interval_bounds_work() {
        assert_eq!(
            call("presence.bounded_sweep_interval", json!({ "interval": 0 })).unwrap(),
            json!(10.0)
        );
        assert_eq!(
            call(
                "presence.bounded_sweep_interval",
                json!({ "interval": null })
            )
            .unwrap(),
            json!(10.0)
        );
        assert_eq!(
            call(
                "presence.bounded_sweep_interval",
                json!({ "interval": 0.001 })
            )
            .unwrap(),
            json!(0.1)
        );
        assert_eq!(
            call(
                "presence.bounded_sweep_interval",
                json!({ "interval": 999 })
            )
            .unwrap(),
            json!(25.0)
        );

        let ann = call(
            "presence.announce",
            json!({ "conv_id": "c1", "title": "Fix", "phase": "working", "now": 100.0 }),
        )
        .unwrap();
        let rec = call(
            "presence.record_files",
            json!({
                "peer": ann["peer"],
                "file_list": [{"path": "a.py"}, {"path": "b.py"}, {"path": "a.py"}],
                "now": 101.0
            }),
        )
        .unwrap();
        assert_eq!(rec["peer"]["files"], json!(["a.py", "b.py"]));
        assert_eq!(rec["decorated"]["statusLabel"], "editing a.py");

        let idle = call(
            "presence.mark_idle",
            json!({ "peer": rec["peer"], "now": 102.0 }),
        )
        .unwrap();
        assert_eq!(idle["decorated"]["status"], "idle");
        assert_eq!(idle["decorated"]["statusLabel"], "idle");
    }

    #[test]
    fn server_boot_reclaim_and_era_and_ownership_work() {
        let foreign = call(
            "server_boot.decide_reclaim",
            json!({ "pid": 999, "host": "other", "hostname": "mine", "serving_threshold": 30.0 }),
        )
        .unwrap();
        assert_eq!(foreign["action"], "refuse");
        assert!(foreign["log_message"]
            .as_str()
            .unwrap()
            .contains("held by another host"));

        let wedged = call(
            "server_boot.decide_reclaim",
            json!({
                "pid": 123, "host": "mine", "hostname": "mine",
                "is_live_server": true, "wedge_age": 95.0, "serving_threshold": 30.0
            }),
        )
        .unwrap();
        assert_eq!(wedged["action"], "refuse");
        assert!(wedged["log_message"]
            .as_str()
            .unwrap()
            .contains("WEDGED local server"));

        let dead = call(
            "server_boot.decide_reclaim",
            json!({
                "pid": 123, "host": "mine", "hostname": "mine",
                "is_live_server": false, "serving_threshold": 30.0
            }),
        )
        .unwrap();
        assert_eq!(dead["action"], "reclaim");

        let stamp = call(
            "server_boot.format_lock_stamp",
            json!({
                "pid": 42, "hostname": "h1",
                "current_owner": { "boot": "b1", "pid_namespace": "ns1" }
            }),
        )
        .unwrap();
        assert_eq!(
            stamp.as_str().unwrap(),
            "42@h1\n{\"boot\": \"b1\", \"pid_namespace\": \"ns1\"}\n"
        );

        let era_retire = call(
            "server_boot.plan_host_era_retirement",
            json!({
                "entry_line": "41@h1",
                "era_line": "{\"boot\": \"b1\", \"pid_namespace\": \"old\"}",
                "hostname": "h1",
                "current_owner": { "boot": "b1", "pid_namespace": "new" }
            }),
        )
        .unwrap();
        assert_eq!(era_retire["action"], "retire_era");
        assert_eq!(era_retire["record_era"]["host"], "h1");
    }

    #[test]
    fn resource_control_dependencies_and_validation_work() {
        assert!(call(
            "resource_control.validate_owner",
            json!({ "owner_user_id": true, "task_id": "t1" })
        )
        .is_err());
        assert_eq!(
            call(
                "resource_control.validate_owner",
                json!({ "owner_user_id": 7, "task_id": "t1" })
            )
            .unwrap(),
            json!(true)
        );

        let mut st = call(
            "resource_control.controller_init",
            json!({
                "controller_id": "cid-2",
                "resources": [
                    { "id": "execution.root", "unit": "count", "scope": "process", "dependencies": ["model.requests"] },
                    { "id": "model.requests", "unit": "count", "scope": "process", "dependencies": [] },
                ],
                "control": {
                    "sample_seconds": 5, "healthy_samples_before_growth": 2,
                    "cooldown_seconds": 15, "evaluation_seconds": 30,
                    "stagnation_backoff_seconds": 60, "growth_fraction": 0.25,
                }
            }),
        )
        .unwrap();
        for rid in ["execution.root", "model.requests"] {
            st = call(
                "resource_control.controller_bind",
                json!({
                    "state": st, "resource_id": rid,
                    "minimum": 1, "maximum": 32, "automatic": true,
                    "sample": { "capacity": 4 }
                }),
            )
            .unwrap()["state"]
                .clone();
        }
        // Grow order: dependency first (model.requests before execution.root)
        let plan_grow = call(
            "resource_control.controller_plan",
            json!({ "state": st, "changes": { "execution.root": 6, "model.requests": 6 }, "reason": "policy" }),
        )
        .unwrap();
        let begin_grow = call(
            "resource_control.controller_begin_apply",
            json!({ "state": st, "plan": plan_grow }),
        )
        .unwrap();
        let grow_keys: Vec<&str> = begin_grow["order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["key"].as_str().unwrap())
            .collect();
        assert_eq!(grow_keys, vec!["model.requests", "execution.root"]);

        // Shrink order: upstream first (execution.root before model.requests)
        let plan_shrink = call(
            "resource_control.controller_plan",
            json!({ "state": st, "changes": { "execution.root": 2, "model.requests": 2 }, "reason": "policy" }),
        )
        .unwrap();
        let begin_shrink = call(
            "resource_control.controller_begin_apply",
            json!({ "state": st, "plan": plan_shrink }),
        )
        .unwrap();
        let shrink_keys: Vec<&str> = begin_shrink["order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["key"].as_str().unwrap())
            .collect();
        assert_eq!(shrink_keys, vec!["execution.root", "model.requests"]);
    }

    #[test]
    fn desktop_wire_tiers_migration_and_commands_work() {
        let contract = json!({
            "x-pairing": { "fragment_key": "tofu-pair", "via_key": "via", "short_code_digits": 6 },
            "x-permission-tiers": {
                "order": ["read", "write", "exec", "codex_login"],
                "default": { "read": true, "write": false, "exec": false, "codex_login": false },
                "permission_keys": { "write": "allow_write", "exec": "allow_exec", "codex_login": "allow_codex_login" }
            },
            "x-command-tiers": { "desktop_list_files": "read", "desktop_run_command": "exec" },
            "x-command-param-tiers": {
                "desktop_system_info": { "param": "type", "values": { "kill": "exec" } }
            },
            "x-migration": { "legacy_remote_server_key": "remote_server", "attachments_key": "attachments" }
        });

        let flags = call(
            "desktop_wire.tier_info",
            json!({
                "contract": contract,
                "op": "permission_flags",
                "permissions": { "allow_write": true, "allow_exec": false, "allow_codex_login": true }
            }),
        )
        .unwrap();
        assert_eq!(flags, json!(["--allow-write", "--allow-codex-login"]));

        let code_join = call(
            "desktop_wire.parse_join_input",
            json!({ "contract": contract, "text": "https://home.example/p/ 123456" }),
        )
        .unwrap();
        assert_eq!(code_join["kind"], "pairing_link");
        assert_eq!(code_join["server_url"], "https://home.example/p");

        let legacy_join = call(
            "desktop_wire.parse_join_input",
            json!({ "contract": contract, "text": "https://home.example/\ttok_1" }),
        )
        .unwrap();
        assert_eq!(legacy_join["kind"], "legacy_connect_line");

        let migrated = call(
            "desktop_wire.migrate_attachments",
            json!({
                "contract": contract,
                "cfg": {
                    "remote_server": { "url": "https://tofu.example/", "secret": "tok_OLD" },
                    "attach_candidates": ["http://10.0.0.2:15000"]
                }
            }),
        )
        .unwrap();
        assert_eq!(migrated["changed"], true);
        assert_eq!(migrated["updates"]["remote_server"], json!({}));
        assert_eq!(
            migrated["updates"]["attachments"][0]["url"],
            "https://tofu.example"
        );

        let cmd = call(
            "desktop_wire.build_node_command",
            json!({ "resolved": "/opt/bin/tofu", "args": ["--allow-write"] }),
        )
        .unwrap();
        assert_eq!(cmd, json!(["/opt/bin/tofu", "node", "--allow-write"]));

        let tok = call(
            "desktop_wire.resolve_process_agent_token",
            json!({ "raw": "", "entropy_hex": "00112233445566778899aabbccddeeff", "env_name": "TOFU_DESKTOP_AGENT_TOKEN" }),
        )
        .unwrap();
        assert!(!tok["token"].as_str().unwrap().is_empty());
        assert_eq!(tok["child_env"]["TOFU_DESKTOP_AGENT_TOKEN"], tok["token"]);
    }
}

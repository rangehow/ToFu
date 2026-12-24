//! Pure-Rust core for `packages/tofu-front-rs/host/src/desktop_domain`.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::desktop::schemas::is_valid_system_facts;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_bridge_format_result",
    "desktop_bridge_system_facts",
    "desktop_bridge_sanitize_protocol_features",
    "desktop_bridge_device_summary",
    "desktop_bridge_devices_listing",
    "desktop_bridge_match_devices",
    "desktop_bridge_resolve_device_target",
    "desktop_bridge_addressing_enqueue_error",
    "desktop_bridge_permission_refusal",
    "desktop_bridge_register_agent_merge",
    "desktop_bridge_validate_timeout",
    "desktop_bridge_validate_stream_limits",
    "desktop_bridge_attach_existing_check",
    "desktop_bridge_sweep_streams_plan",
    "desktop_bridge_resolve_streams_plan",
    "desktop_bridge_reassemble_stream",
    "desktop_bridge_consume_command",
    "desktop_bridge_take_pending_plan",
    "desktop_bridge_expire_lost_agents_plan",
    "desktop_bridge_disconnect_credential_plan",
    "desktop_bridge_settle_lost_claims_plan",
];

fn registration_properties() -> &'static Map<String, Value> {
    static PROPERTIES: OnceLock<Map<String, Value>> = OnceLock::new();
    PROPERTIES.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../contracts/desktop_bridge_v3.schema.json"
        ))
        .expect("desktop bridge contract is valid JSON");
        contract["$defs"]["AgentRegistration"]["properties"]
            .as_object()
            .expect("desktop bridge contract declares agent registration properties")
            .clone()
    })
}

fn protocol_features() -> &'static Map<String, Value> {
    registration_properties()["protocol_features"]["properties"]
        .as_object()
        .expect("desktop bridge contract declares protocol features")
}

pub use tofu_contracts::desktop_device_waits::fold_selector as py_casefold;

pub fn py_single_quote_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr_val(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_single_quote_repr(s),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_repr_val).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(obj) => {
            let parts: Vec<String> = obj
                .iter()
                .map(|(k, val)| format!("{}: {}", py_single_quote_repr(k), py_repr_val(val)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_str_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr_val(other),
    }
}

use tofu_contracts::py_compat::py_truthy_opt as is_truthy;

fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (i, ch) in digits.chars().enumerate() {
        let rem = digits.len() - i;
        if i > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn py_int_val(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn required_tier(cmd_type: &str, params: Option<&Map<String, Value>>) -> Option<&'static str> {
    if cmd_type == "desktop_system_info" {
        if let Some(p) = params {
            if p.get("type").and_then(Value::as_str) == Some("kill") {
                return Some("exec");
            }
        }
    }
    match cmd_type {
        "desktop_list_files"
        | "desktop_read_file"
        | "desktop_system_info"
        | "paper_resolve"
        | "resource_workspace_version"
        | "resource_workspace_read"
        | "resource_workspace_list"
        | "resource_workspace_export"
        | "resource_workspace_seal_mutation"
        | "project_list_dir"
        | "project_read_files"
        | "project_grep_search"
        | "project_find_files" => Some("read"),
        "desktop_write_file"
        | "desktop_move_file"
        | "project_write_file"
        | "resource_workspace_import"
        | "resource_workspace_mutate"
        | "resource_workspace_upload_file"
        | "project_apply_diff"
        | "project_edit_file" => Some("write"),
        "desktop_run_command"
        | "desktop_open_file"
        | "desktop_open_app"
        | "project_run_command"
        | "paper_build"
        | "resource_workspace_execute"
        | "node_browser_exec" => Some("exec"),
        "desktop_gui_action"
        | "desktop_screenshot"
        | "desktop_step"
        | "desktop_clipboard"
        | "desktop_ax_tree"
        | "desktop_stream_control" => Some("gui"),
        "egress_http"
        | "egress_http_stream"
        | "resource_public_page_stream"
        | "resource_public_web_probe"
        | "resource_tcp_open"
        | "adapter_ensure"
        | "adapter_status"
        | "adapter_stop" => Some("egress"),
        "codex_login_read" => Some("codex_login"),
        "egress_cancel" | "paper_build_cancel" | "resource_workspace_cancel_execution" => {
            Some("control")
        }
        _ => None,
    }
}

fn granted_tiers(capabilities: Option<&Map<String, Value>>) -> HashMap<&'static str, bool> {
    let mut m = HashMap::new();
    m.insert("read", true);
    for t in ["write", "exec", "gui", "egress", "codex_login"] {
        m.insert(t, capabilities.is_some_and(|c| is_truthy(c.get(t))));
    }
    m
}

fn tier_refusal(
    cmd_type: &str,
    params: Option<&Map<String, Value>>,
    tiers: &HashMap<&'static str, bool>,
    node_label: &str,
) -> Option<String> {
    let Some(tier) = required_tier(cmd_type, params) else {
        return Some(format!("Unknown command: {cmd_type}"));
    };
    if tier == "control" || *tiers.get(tier).unwrap_or(&false) {
        return None;
    }
    Some(format!(
        "{cmd_type} needs the {tier} permission, which {node_label} has not \
         granted. The owner can enable it in the Tofu desktop app under \
         Permissions."
    ))
}

pub fn match_devices_slice<'a>(agents: &'a [Value], selector: &str) -> Vec<&'a Value> {
    let exact: Vec<&Value> = agents
        .iter()
        .filter(|a| a.get("agent_id").and_then(Value::as_str) == Some(selector))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let sel_cf = py_casefold(selector);
    agents
        .iter()
        .filter(|a| {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            py_casefold(name) == sel_cf
        })
        .collect()
}

fn device_summary_str(agent: &Value) -> String {
    let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
    let disp = if name.is_empty() { aid } else { name };
    let label = format!("{disp} (agent {aid})");
    let Some(sys) = agent.get("system").and_then(Value::as_object) else {
        let plat = agent
            .get("platform")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        return format!("{label}: platform {plat}, system facts not reported (older agent)");
    };
    let mut parts = Vec::new();
    let os = sys.get("os").and_then(Value::as_str).unwrap_or("");
    let rel = sys.get("release").and_then(Value::as_str).unwrap_or("");
    let os_rel = if !os.is_empty() && !rel.is_empty() {
        format!("{os} {rel}")
    } else if !os.is_empty() {
        os.to_string()
    } else {
        rel.to_string()
    };
    parts.push(os_rel);
    if let Some(arch) = sys
        .get("arch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(arch.to_string());
    }
    if let Some(shells) = sys.get("shells").and_then(Value::as_object) {
        let def = shells.get("default").and_then(Value::as_str).unwrap_or("");
        let avail: Vec<&str> = shells
            .get("available")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        parts.push(format!(
            "default shell {def} (available: {})",
            avail.join(", ")
        ));
    }
    format!("{label}: {}", parts.join(", "))
}

fn devices_listing_str(agents: &[Value]) -> String {
    if agents.is_empty() {
        return "None of your devices is online.".to_string();
    }
    let mut ordered: Vec<&Value> = agents.iter().collect();
    ordered.sort_by(|a, b| {
        let na = py_casefold(a.get("name").and_then(Value::as_str).unwrap_or(""));
        let nb = py_casefold(b.get("name").and_then(Value::as_str).unwrap_or(""));
        let ia = a.get("agent_id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("agent_id").and_then(Value::as_str).unwrap_or("");
        na.cmp(&nb).then_with(|| ia.cmp(ib))
    });
    let lines: Vec<String> = ordered
        .iter()
        .map(|a| format!(" - {}", device_summary_str(a)))
        .collect();
    format!("Your online devices:\n{}", lines.join("\n"))
}

fn project_system_facts(v: &Value) -> Option<Value> {
    if !is_valid_system_facts(v) {
        return None;
    }
    let obj = v.as_object()?;
    let shells = obj.get("shells")?.as_object()?;
    let avail = shells.get("available")?.as_array()?;
    let def = shells.get("default")?.as_str()?;
    if !avail.iter().any(|item| item.as_str() == Some(def)) {
        return None;
    }
    let mut out = Map::new();
    for key in ["os", "release", "version", "arch"] {
        if let Some(val) = obj.get(key) {
            out.insert(key.to_string(), val.clone());
        }
    }
    out.insert(
        "shells".into(),
        json!({
            "available": avail,
            "default": def,
        }),
    );
    Some(Value::Object(out))
}

fn sanitize_protocol_features(v: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(obj) = v.and_then(Value::as_object) else {
        return out;
    };
    for key in protocol_features().keys() {
        if let Some(raw) = obj.get(key) {
            if let Some(i) = raw.as_i64() {
                if i >= 0 {
                    out.insert(key.clone(), Value::Number(i.into()));
                }
            }
        }
    }
    out
}

fn command_active_snapshot(
    cmd: &Map<String, Value>,
    agents: &Map<String, Value>,
    now: f64,
    connected_window_s: f64,
) -> bool {
    let Some(claimed) = cmd.get("claimed_agent_id").and_then(Value::as_str) else {
        return false;
    };
    let Some(agent) = agents.get(claimed).and_then(Value::as_object) else {
        return false;
    };
    let cmd_user = cmd.get("user_id").and_then(Value::as_str).unwrap_or("");
    let agent_user = agent.get("user_id").and_then(Value::as_str).unwrap_or("");
    if agent_user != cmd_user {
        return false;
    }
    let last_seen = agent
        .get("last_seen")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if now - last_seen >= connected_window_s {
        return false;
    }
    let cid = cmd.get("id").and_then(Value::as_str).unwrap_or("");
    agent
        .get("active_command_ids")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(cid)))
}

fn command_owned_by_poller(
    cmd: Option<&Map<String, Value>>,
    agent_id: &str,
    user_id: &str,
) -> bool {
    let Some(cmd) = cmd else {
        return false;
    };
    let cmd_user = cmd.get("user_id").and_then(Value::as_str).unwrap_or("");
    if cmd_user != user_id {
        return false;
    }
    let claimed = cmd
        .get("claimed_agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    !agent_id.is_empty() && claimed == agent_id
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_bridge_format_result" => {
            let cmd_type = payload
                .get("cmd_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let result = payload.get("result").unwrap_or(&Value::Null);
            Ok(format_desktop_result(cmd_type, result))
        }
        "desktop_bridge_system_facts" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(project_system_facts(value).unwrap_or(Value::Null))
        }
        "desktop_bridge_sanitize_protocol_features" => Ok(Value::Object(
            sanitize_protocol_features(payload.get("value")),
        )),
        "desktop_bridge_device_summary" => {
            let agent = payload.get("agent").unwrap_or(&Value::Null);
            Ok(Value::String(device_summary_str(agent)))
        }
        "desktop_bridge_devices_listing" => {
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(devices_listing_str(&agents)))
        }
        "desktop_bridge_match_devices" => {
            let agents = payload
                .get("agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let selector = payload
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("");
            let matched: Vec<Value> = match_devices_slice(&agents, selector)
                .into_iter()
                .cloned()
                .collect();
            Ok(Value::Array(matched))
        }
        "desktop_bridge_resolve_device_target" => resolve_device_target(payload),
        "desktop_bridge_addressing_enqueue_error" => addressing_enqueue_error(payload),
        "desktop_bridge_permission_refusal" => permission_refusal(payload),
        "desktop_bridge_register_agent_merge" => register_agent_merge(payload),
        "desktop_bridge_validate_timeout" => validate_timeout(payload),
        "desktop_bridge_validate_stream_limits" => validate_stream_limits(payload),
        "desktop_bridge_attach_existing_check" => attach_existing_check(payload),
        "desktop_bridge_sweep_streams_plan" => sweep_streams_plan(payload),
        "desktop_bridge_resolve_streams_plan" => resolve_streams_plan(payload),
        "desktop_bridge_reassemble_stream" => reassemble_stream(payload),
        "desktop_bridge_consume_command" => consume_command(payload),
        "desktop_bridge_take_pending_plan" => take_pending_plan(payload),
        "desktop_bridge_expire_lost_agents_plan" => expire_lost_agents_plan(payload),
        "desktop_bridge_disconnect_credential_plan" => disconnect_credential_plan(payload),
        "desktop_bridge_settle_lost_claims_plan" => settle_lost_claims_plan(payload),
        _ => Err(OpsError::value_error(format!("unknown bridge op: {op}"))),
    }
}

fn format_desktop_result(cmd_type: &str, result: &Value) -> Value {
    match result {
        Value::Null => Value::String("(no output)".to_string()),
        Value::String(s) => Value::String(s.clone()),
        Value::Object(obj) => {
            if obj.get("file_receipts_version").and_then(Value::as_i64) == Some(1) {
                if let Some(output) = obj.get("output") {
                    return format_desktop_result(cmd_type, output);
                }
            }
            if is_truthy(obj.get("error")) {
                return Value::String(format!("Error: {}", py_str_val(&obj["error"])));
            }
            if cmd_type == "project_find_files" {
                if let Some(files) = obj.get("files").and_then(Value::as_str) {
                    return Value::String(files.to_string());
                }
            }
            if cmd_type == "project_list_dir" {
                if let Some(entries) = obj.get("entries").and_then(Value::as_array) {
                    let path_label = obj
                        .get("path")
                        .filter(|v| is_truthy(Some(v)))
                        .map(py_str_val)
                        .unwrap_or_else(|| ".".to_string());
                    let header = format!("Directory: {path_label}");
                    let mut output_chars = header.chars().count();
                    let mut lines = vec![header];
                    let mut shown = 0usize;
                    for entry in entries {
                        let Some(eobj) = entry.as_object() else {
                            continue;
                        };
                        let name = eobj
                            .get("name")
                            .filter(|v| is_truthy(Some(v)))
                            .map(py_str_val)
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let entry_type = eobj.get("type").and_then(Value::as_str);
                        let is_dir = entry_type == Some("dir");
                        let mut rendered = if is_dir {
                            format!("  {name}/")
                        } else {
                            format!("  {name}")
                        };
                        if let Some(et @ ("symlink" | "special")) = entry_type {
                            rendered.push_str(&format!(" [{et}]"));
                        } else if !is_dir {
                            if let Some(sz) = eobj.get("size").and_then(Value::as_i64) {
                                rendered.push_str(&format!(" ({sz} bytes)"));
                            }
                        }
                        let rlen = rendered.chars().count();
                        if output_chars + rlen + 1 > 64_000 {
                            break;
                        }
                        lines.push(rendered);
                        output_chars += rlen + 1;
                        shown += 1;
                    }
                    if is_truthy(obj.get("truncated")) || shown < entries.len() {
                        lines.push(format!(
                            "… [listing truncated after {shown} entries; use a narrower relative path]"
                        ));
                    }
                    return Value::String(lines.join("\n"));
                }
            }
            if cmd_type == "desktop_screenshot"
                && (obj.get("base64").is_some_and(Value::is_string)
                    || obj.get("image_base64").is_some_and(Value::is_string))
            {
                let b64 = obj
                    .get("base64")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| obj.get("image_base64").and_then(Value::as_str))
                    .unwrap_or("");
                let fmt = obj
                    .get("format")
                    .filter(|v| is_truthy(Some(v)))
                    .map(py_str_val)
                    .unwrap_or_else(|| "jpeg".to_string());
                let view_w = obj
                    .get("width")
                    .map(py_str_val)
                    .unwrap_or_else(|| "?".to_string());
                let view_h = obj
                    .get("height")
                    .map(py_str_val)
                    .unwrap_or_else(|| "?".to_string());
                let real_w = obj
                    .get("real_width")
                    .filter(|v| is_truthy(Some(v)))
                    .map(py_str_val)
                    .unwrap_or_else(|| view_w.clone());
                let real_h = obj
                    .get("real_height")
                    .filter(|v| is_truthy(Some(v)))
                    .map(py_str_val)
                    .unwrap_or_else(|| view_h.clone());
                let size_bytes = py_int_val(obj.get("size_bytes")).unwrap_or(0);
                let scaled_note =
                    if (real_w.as_str(), real_h.as_str()) != (view_w.as_str(), view_h.as_str()) {
                        format!(", screen {real_w}×{real_h}")
                    } else {
                        String::new()
                    };
                return json!({
                    "__screenshot__": true,
                    "dataUrl": format!("data:image/{fmt};base64,{b64}"),
                    "format": fmt,
                    "originalSize": size_bytes,
                    "compressedSize": size_bytes,
                    "compressionApplied": false,
                    "_text_fallback": format!(
                        "Desktop screenshot captured (view {view_w}×{view_h}{scaled_note}). \
                         The image is displayed above — analyze it visually; \
                         desktop_gui_action coordinates are mapped back to real screen pixels automatically."
                    ),
                });
            }
            if cmd_type == "desktop_list_files" {
                if let Some(raw_entries) = obj.get("entries").and_then(Value::as_array) {
                    let path_label = obj
                        .get("path")
                        .filter(|v| is_truthy(Some(v)))
                        .map(py_str_val)
                        .unwrap_or_else(|| ".".to_string());
                    let entries: Vec<&Map<String, Value>> =
                        raw_entries.iter().filter_map(Value::as_object).collect();
                    let header = format!("Directory: {path_label} ({} entries)", entries.len());
                    let mut output_chars = header.chars().count();
                    let mut lines = vec![header];
                    let mut shown = 0usize;
                    for eobj in &entries {
                        let name = eobj
                            .get("name")
                            .filter(|v| is_truthy(Some(v)))
                            .map(py_str_val)
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let is_dir = eobj.get("type").and_then(Value::as_str) == Some("dir");
                        let mut rendered = if is_dir {
                            format!("  {name}/")
                        } else {
                            format!("  {name}")
                        };
                        if !is_dir {
                            if let Some(sz) = eobj.get("size").and_then(Value::as_i64) {
                                rendered.push_str(&format!(" ({} bytes)", format_commas(sz)));
                            }
                        }
                        let rlen = rendered.chars().count();
                        if output_chars + rlen + 1 > 64_000 {
                            break;
                        }
                        lines.push(rendered);
                        output_chars += rlen + 1;
                        shown += 1;
                    }
                    let total = obj.get("total").and_then(Value::as_i64);
                    if shown < entries.len() || total.is_some_and(|t| t > shown as i64) {
                        let of_total = match total {
                            Some(t) => format!(" of {t}"),
                            None => String::new(),
                        };
                        lines.push(format!(
                            "… [listing truncated: showing {shown}{of_total}; narrow the path]"
                        ));
                    }
                    return Value::String(lines.join("\n"));
                }
            }
            if cmd_type == "desktop_run_command" && obj.contains_key("exit_code") {
                let mut parts = Vec::new();
                let stdout = obj
                    .get("stdout")
                    .filter(|v| is_truthy(Some(v)))
                    .map(py_str_val)
                    .unwrap_or_default();
                let stderr = obj
                    .get("stderr")
                    .filter(|v| is_truthy(Some(v)))
                    .map(py_str_val)
                    .unwrap_or_default();
                if !stdout.is_empty() {
                    parts.push(format!("stdout: {stdout}"));
                }
                if is_truthy(obj.get("stdout_truncated")) {
                    let n = py_int_val(obj.get("stdout_truncated")).unwrap_or(0);
                    parts.push(format!(
                        "[stdout truncated: {} chars total, showing first 100,000]",
                        format_commas(n)
                    ));
                }
                if !stderr.is_empty() {
                    parts.push(format!("stderr: {stderr}"));
                }
                if is_truthy(obj.get("stderr_truncated")) {
                    let n = py_int_val(obj.get("stderr_truncated")).unwrap_or(0);
                    parts.push(format!(
                        "[stderr truncated: {} chars total, showing first 20,000]",
                        format_commas(n)
                    ));
                }
                parts.push(format!("exit_code: {}", py_str_val(&obj["exit_code"])));
                return Value::String(parts.join("\n"));
            }
            let mut parts = Vec::with_capacity(obj.len());
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    if arr.len() > 20 {
                        parts.push(format!("{k}: [{} items]", arr.len()));
                        continue;
                    }
                }
                parts.push(format!("{k}: {}", py_str_val(v)));
            }
            Value::String(parts.join("\n"))
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                return Value::String("(empty list)".to_string());
            }
            let mut lines = Vec::new();
            for item in arr.iter().take(200) {
                if let Some(iobj) = item.as_object() {
                    let name = match iobj.get("name") {
                        Some(v) => py_str_val(v),
                        None => py_repr_val(item),
                    };
                    let is_dir = is_truthy(iobj.get("is_dir"));
                    let size_val = iobj.get("size");
                    let prefix = if is_dir { "[DIR] " } else { "[FILE] " };
                    let suffix = match size_val {
                        Some(v) if !is_dir && is_truthy(Some(v)) => {
                            format!("  ({} bytes)", py_str_val(v))
                        }
                        _ => String::new(),
                    };
                    lines.push(format!("{prefix}{name}{suffix}"));
                } else {
                    lines.push(py_str_val(item));
                }
            }
            if arr.len() > 200 {
                lines.push(format!("... and {} more items", arr.len() - 200));
            }
            Value::String(lines.join("\n"))
        }
        other => Value::String(py_str_val(other)),
    }
}

fn resolve_device_target(payload: &Value) -> OpsResult<Value> {
    let selector = payload
        .get("selector")
        .and_then(Value::as_str)
        .unwrap_or("");
    let agents = payload
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let online: Vec<Value> = agents
        .iter()
        .filter(|a| a.get("online").and_then(Value::as_bool).unwrap_or(false))
        .cloned()
        .collect();
    let matches = match_devices_slice(&agents, selector);
    if matches.len() > 1 {
        let names: Vec<String> = matches
            .iter()
            .map(|a| {
                let aid = a.get("agent_id").and_then(Value::as_str).unwrap_or("");
                let name = a.get("name").and_then(Value::as_str).unwrap_or("");
                let disp = if name.is_empty() { aid } else { name };
                format!("{disp} (agent {aid})")
            })
            .collect();
        return Ok(json!({
            "agent": Value::Null,
            "error": format!(
                "Several of your devices match {}: {}. Retry with device set to one agent ID.",
                py_single_quote_repr(selector),
                names.join(", ")
            ),
        }));
    }
    if matches.is_empty() {
        return Ok(json!({
            "agent": Value::Null,
            "error": format!(
                "None of your devices has the agent ID or name {}. {}",
                py_single_quote_repr(selector),
                devices_listing_str(&online)
            ),
        }));
    }
    let agent = matches[0];
    if !agent
        .get("online")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
        let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
        let disp = if name.is_empty() { aid } else { name };
        return Ok(json!({
            "agent": agent,
            "error": format!(
                "Device {disp} (agent {aid}) is offline. {}",
                devices_listing_str(&online)
            ),
        }));
    }
    Ok(json!({ "agent": agent, "error": Value::Null }))
}

fn addressing_enqueue_error(payload: &Value) -> OpsResult<Value> {
    let target_agent_id = payload
        .get("target_agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let all_online = payload
        .get("online_agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let online: Vec<Value> = all_online
        .into_iter()
        .filter(|a| a.get("user_id").and_then(Value::as_str).unwrap_or("") == user_id)
        .collect();
    if let Some(target) = target_agent_id {
        if !online
            .iter()
            .any(|a| a.get("agent_id").and_then(Value::as_str) == Some(target))
        {
            return Ok(Value::String(format!(
                "target desktop agent {} is not online for this bridge user ({} own agent(s) online)",
                py_single_quote_repr(target),
                online.len()
            )));
        }
        return Ok(Value::Null);
    }
    if online.len() > 1 {
        return Ok(Value::String(format!(
            "{} of your desktop devices are online and the command names none, \
             so it was not sent. Retry with device set to one agent ID or name \
             (target_agent_id for direct bridge callers). {}",
            online.len(),
            devices_listing_str(&online)
        )));
    }
    Ok(Value::Null)
}

fn permission_refusal(payload: &Value) -> OpsResult<Value> {
    let cmd_type = payload
        .get("cmd_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let params = payload.get("params").and_then(Value::as_object);
    let agent = payload
        .get("agent")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("agent required"))?;
    let home = payload
        .get("home_tiers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let aid = agent.get("agent_id").and_then(Value::as_str).unwrap_or("");
    let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
    let disp = if name.is_empty() { aid } else { name };
    let label = format!("device {disp} (agent {aid})");
    let dev_tiers = granted_tiers(agent.get("capabilities").and_then(Value::as_object));
    if let Some(refusal) = tier_refusal(cmd_type, params, &dev_tiers, &label) {
        return Ok(Value::String(format!("permission_denied: {refusal}")));
    }
    if let Some(tier) = required_tier(cmd_type, params) {
        if tier != "control" && !is_truthy(home.get(tier)) {
            return Ok(Value::String(format!(
                "permission_denied: {cmd_type} needs the {tier} permission, which this Home \
                 does not allow on {label} (new devices start read-only). The owner can \
                 raise the Home ceiling on the Devices page \
                 (PUT /api/v4/devices/{aid}/ceiling)."
            )));
        }
    }
    Ok(Value::Null)
}

fn register_agent_merge(payload: &Value) -> OpsResult<Value> {
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let meta = payload
        .get("meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let prev = payload
        .get("prev")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let owner = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let key_id = payload.get("key_id").and_then(Value::as_str).unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let window = payload
        .get("connected_window_s")
        .and_then(Value::as_f64)
        .unwrap_or(15.0);
    let merged_manifest = payload
        .get("merged_manifest")
        .cloned()
        .unwrap_or(Value::Null);
    let resync_required = payload
        .get("resync_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let reconnected = prev.is_empty()
        || prev.get("user_id").and_then(Value::as_str) != Some(owner)
        || (now - prev.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0)) >= window;
    let epoch = if reconnected {
        prev.get("connection_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1
    } else {
        prev.get("connection_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(1)
    };
    let connected_at = if reconnected {
        now
    } else {
        prev.get("connected_at")
            .and_then(Value::as_f64)
            .unwrap_or(now)
    };
    let protocol_features = if meta.contains_key("protocol_features") {
        sanitize_protocol_features(meta.get("protocol_features"))
    } else {
        prev.get("protocol_features")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let observations: Vec<Value> = match meta.get("network_observations").and_then(Value::as_array)
    {
        Some(arr) => arr
            .iter()
            .filter(|o| {
                o.as_object()
                    .and_then(|m| m.get("source_node_id"))
                    .and_then(Value::as_str)
                    == Some(agent_id)
            })
            .cloned()
            .collect(),
        None => prev
            .get("network_observations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };
    let dynamic_state = match meta.get("dynamic_state").and_then(Value::as_object) {
        Some(obj) => Value::Object(obj.clone()),
        None => prev.get("dynamic_state").cloned().unwrap_or(Value::Null),
    };
    let active_ids: Vec<Value> = match meta.get("active_command_ids").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => Vec::new(),
    };
    let pick_str = |key: &str| -> String {
        if is_truthy(meta.get(key)) {
            py_str_val(&meta[key])
        } else if is_truthy(prev.get(key)) {
            py_str_val(&prev[key])
        } else {
            String::new()
        }
    };
    let name = pick_str("name");
    let platform = pick_str("platform");
    let version = pick_str("version");
    let capabilities = match meta.get("capabilities").and_then(Value::as_object) {
        Some(c) => Value::Object(c.clone()),
        None => prev
            .get("capabilities")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    };
    let share_roots = match meta.get("share_roots").and_then(Value::as_array) {
        Some(s) => Value::Array(s.clone()),
        None => prev
            .get("share_roots")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
    };
    let system = if meta.contains_key("system") {
        project_system_facts(&meta["system"]).unwrap_or(Value::Null)
    } else {
        prev.get("system").cloned().unwrap_or(Value::Null)
    };
    let kind = match meta.get("kind").and_then(Value::as_str) {
        Some("computer") => Value::String("computer".into()),
        Some("server") => Value::String("server".into()),
        _ => prev.get("kind").cloned().unwrap_or(Value::Null),
    };
    let route = meta.get("route").filter(|route| {
        registration_properties()["route"]["enum"]
            .as_array()
            .expect("desktop bridge contract declares route values")
            .contains(route)
    });
    let rtt_ms = if meta.contains_key("rtt_ms") {
        meta.get("rtt_ms")
            .and_then(Value::as_u64)
            .map(Value::from)
            .unwrap_or(Value::Null)
    } else if !reconnected {
        prev.get("rtt_ms")
            .and_then(Value::as_u64)
            .map(Value::from)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let registered_at = prev
        .get("registered_at")
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(now);

    let record = json!({
        "agent_id": agent_id,
        "protocol_version": meta.get("protocol_version").cloned().unwrap_or(Value::Null),
        "protocol_features": Value::Object(protocol_features),
        "manifest": merged_manifest,
        "manifest_resync_required": resync_required,
        "network_observations": observations,
        "dynamic_state": dynamic_state,
        "execution_slots": meta.get("execution_slots").cloned().unwrap_or(json!(0)),
        "name": name,
        "platform": platform,
        "version": version,
        "capabilities": capabilities,
        "share_roots": share_roots,
        "system": system,
        "kind": kind,
        "route": route,
        "rtt_ms": rtt_ms,
        "user_id": owner,
        "key_id": key_id,
        "registered_at": registered_at,
        "last_seen": now,
        "connection_epoch": epoch,
        "connected_at": connected_at,
    });
    let connection = if reconnected {
        json!({
            "agent_id": agent_id,
            "user_id": owner,
            "name": name,
            "connection_epoch": epoch,
            "connected_at": connected_at,
        })
    } else {
        Value::Null
    };
    Ok(json!({
        "record": record,
        "active_command_ids": active_ids,
        "reconnected": reconnected,
        "connection": connection,
    }))
}

fn validate_timeout(payload: &Value) -> OpsResult<Value> {
    let v = payload.get("timeout").unwrap_or(&Value::Null);
    if v.is_null() {
        return Ok(Value::Bool(true));
    }
    if v.is_boolean() {
        return Err(OpsError::value_error(
            "Desktop wait timeout must be nonnegative and finite or None",
        ));
    }
    let Some(f) = v.as_f64() else {
        return Err(OpsError::value_error(
            "Desktop wait timeout must be nonnegative and finite or None",
        ));
    };
    if !f.is_finite() || f < 0.0 {
        return Err(OpsError::value_error(
            "Desktop wait timeout must be nonnegative and finite or None",
        ));
    }
    Ok(Value::Bool(true))
}

fn validate_stream_limits(payload: &Value) -> OpsResult<Value> {
    let v = payload.get("stream_limits").unwrap_or(&Value::Null);
    if v.is_null() {
        return Ok(Value::Null);
    }
    let Some(obj) = v.as_object() else {
        return Ok(Value::String("Invalid desktop stream limits".into()));
    };
    let ceilings = [
        ("bytes", 16 * 1024 * 1024i64),
        ("frames", 4096i64),
        ("frame_bytes", 1024 * 1024i64),
    ];
    if obj.len() != ceilings.len() {
        return Ok(Value::String("Invalid desktop stream limits".into()));
    }
    for (k, max_val) in ceilings {
        let Some(val) = obj.get(k).and_then(Value::as_i64) else {
            return Ok(Value::String("Invalid desktop stream limits".into()));
        };
        if !(1..=max_val).contains(&val) {
            return Ok(Value::String("Invalid desktop stream limits".into()));
        }
    }
    Ok(Value::Null)
}

fn attach_existing_check(payload: &Value) -> OpsResult<Value> {
    let cmd = payload
        .get("cmd")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("cmd required"))?;
    let cmd_type = payload
        .get("cmd_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_agent_id = payload
        .get("target_agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let cmd_user = cmd.get("user_id").and_then(Value::as_str);
    let ctype = cmd.get("type").and_then(Value::as_str);
    let ctarget = cmd
        .get("target_agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if cmd_user != Some(user_id) || ctype != Some(cmd_type) || target_agent_id != ctarget {
        return Ok(json!({
            "ok": false,
            "error": "Desktop command id is already used by another command",
        }));
    }
    Ok(json!({ "ok": true }))
}

fn compute_stale_streams(
    now: f64,
    connected_window_s: f64,
    command_ttl_s: f64,
    streams: &Map<String, Value>,
    commands: &Map<String, Value>,
    agents: &Map<String, Value>,
) -> Vec<String> {
    let mut stale = Vec::new();
    for (cid, entry) in streams {
        let cmd = commands.get(cid).and_then(Value::as_object);
        if let Some(c) = cmd {
            let event_set = c.get("event_set").and_then(Value::as_bool).unwrap_or(false);
            let has_ttl = is_truthy(c.get("ttl"));
            if !event_set && !has_ttl {
                continue;
            }
        }
        let ttl = cmd
            .and_then(|c| c.get("ttl"))
            .and_then(Value::as_f64)
            .filter(|&v| v != 0.0)
            .unwrap_or(command_ttl_s);
        let updated_at = entry
            .get("updated_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let active =
            cmd.is_some_and(|c| command_active_snapshot(c, agents, now, connected_window_s));
        if now - updated_at > ttl && !active {
            stale.push(cid.clone());
        }
    }
    stale
}

fn sweep_streams_plan(payload: &Value) -> OpsResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let connected_window_s = payload
        .get("connected_window_s")
        .and_then(Value::as_f64)
        .unwrap_or(15.0);
    let command_ttl_s = payload
        .get("command_ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(90.0);
    let empty = Map::new();
    let streams = payload
        .get("streams")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let commands = payload
        .get("commands")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let agents = payload
        .get("agents")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let stale = compute_stale_streams(
        now,
        connected_window_s,
        command_ttl_s,
        streams,
        commands,
        agents,
    );
    Ok(json!({ "stale_ids": stale }))
}

struct StreamState {
    consumed_seq: i64,
    bytes: usize,
    chunk_seqs: HashSet<i64>,
    updated_at: f64,
    done: bool,
    done_seq: Option<i64>,
    new_chunks: Vec<(i64, String, String)>,
}

fn resolve_streams_plan(payload: &Value) -> OpsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let connected_window_s = payload
        .get("connected_window_s")
        .and_then(Value::as_f64)
        .unwrap_or(15.0);
    let command_ttl_s = payload
        .get("command_ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(90.0);
    let empty = Map::new();
    let streams_in = payload
        .get("streams")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let commands = payload
        .get("commands")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let agents = payload
        .get("agents")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let stale_ids = compute_stale_streams(
        now,
        connected_window_s,
        command_ttl_s,
        streams_in,
        commands,
        agents,
    );
    let stale_set: HashSet<&str> = stale_ids.iter().map(String::as_str).collect();

    let mut states: HashMap<String, StreamState> = HashMap::new();
    for (cid, entry) in streams_in {
        if stale_set.contains(cid.as_str()) {
            continue;
        }
        if let Some(eobj) = entry.as_object() {
            let chunk_seqs: HashSet<i64> = eobj
                .get("chunk_seqs")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            states.insert(
                cid.clone(),
                StreamState {
                    consumed_seq: eobj
                        .get("consumed_seq")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    bytes: eobj.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize,
                    chunk_seqs,
                    updated_at: eobj
                        .get("updated_at")
                        .and_then(Value::as_f64)
                        .unwrap_or(now),
                    done: eobj.get("done").and_then(Value::as_bool).unwrap_or(false),
                    done_seq: eobj.get("done_seq").and_then(Value::as_i64),
                    new_chunks: Vec::new(),
                },
            );
        }
    }

    let mut cmd_stream_errors: HashSet<String> = HashSet::new();
    for (cid, cmd) in commands {
        if is_truthy(cmd.get("stream_error")) {
            cmd_stream_errors.insert(cid.clone());
        }
    }

    let mut count = 0usize;
    let mut unowned_ids: Vec<String> = Vec::new();
    let mut newly_errored: Vec<String> = Vec::new();
    let mut touched: HashSet<String> = HashSet::new();

    for f in &frames {
        let Some(fobj) = f.as_object() else {
            continue;
        };
        let cmd_id = match fobj.get("cmd_id").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s,
            _ => continue,
        };
        let seq_val = fobj.get("seq");
        let seq_is_bool = seq_val.is_some_and(Value::is_boolean);
        let seq = match seq_val {
            Some(Value::Number(n)) => match n.as_i64() {
                Some(i) => i,
                None => continue,
            },
            Some(Value::Bool(b)) => i64::from(*b),
            _ => continue,
        };
        let Some(cmd) = commands.get(cmd_id).and_then(Value::as_object) else {
            unowned_ids.push(cmd_id.to_string());
            continue;
        };
        if !command_owned_by_poller(Some(cmd), agent_id, user_id) {
            unowned_ids.push(cmd_id.to_string());
            continue;
        }
        let bounds = cmd.get("stream_limits").and_then(Value::as_object);
        if bounds.is_some() && cmd_stream_errors.contains(cmd_id) {
            continue;
        }
        let entry = states
            .entry(cmd_id.to_string())
            .or_insert_with(|| StreamState {
                consumed_seq: 0,
                bytes: 0,
                chunk_seqs: HashSet::new(),
                updated_at: now,
                done: false,
                done_seq: None,
                new_chunks: Vec::new(),
            });
        entry.updated_at = now;
        touched.insert(cmd_id.to_string());

        if let Some(b) = bounds {
            let stream_opt = fobj.get("stream").and_then(Value::as_str);
            let data_opt = fobj.get("data").and_then(Value::as_str);
            let invalid = seq_is_bool
                || seq < 1
                || stream_opt.is_none_or(|s| s.chars().count() > 128)
                || data_opt.is_none()
                || fobj
                    .get("_invalid_utf8")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let size = data_opt.map_or(0, str::len);
            if !invalid && (seq <= entry.consumed_seq || entry.chunk_seqs.contains(&seq)) {
                continue;
            }
            let max_frame_bytes = b
                .get("frame_bytes")
                .and_then(Value::as_u64)
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
            let max_bytes = b
                .get("bytes")
                .and_then(Value::as_u64)
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
            let max_frames = b
                .get("frames")
                .and_then(Value::as_u64)
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
            if invalid
                || size > max_frame_bytes
                || entry.bytes.saturating_add(size) > max_bytes
                || entry.chunk_seqs.len() >= max_frames
            {
                cmd_stream_errors.insert(cmd_id.to_string());
                newly_errored.push(cmd_id.to_string());
                continue;
            }
            entry.bytes = entry.bytes.saturating_add(size);
        }
        if entry.chunk_seqs.insert(seq) {
            let stream_str = fobj
                .get("stream")
                .filter(|v| is_truthy(Some(v)))
                .map(py_str_val)
                .unwrap_or_else(|| "stdout".to_string());
            let data_str = fobj
                .get("data")
                .filter(|v| is_truthy(Some(v)))
                .map(py_str_val)
                .unwrap_or_default();
            entry.new_chunks.push((seq, stream_str, data_str));
            count += 1;
        }
        if is_truthy(fobj.get("done")) {
            entry.done = true;
            entry.done_seq = Some(seq);
        }
    }

    let mut mutations = Map::new();
    for cid in touched {
        if let Some(st) = states.remove(&cid) {
            let chunks_json: Vec<Value> = st
                .new_chunks
                .into_iter()
                .map(|(s, kind, data)| json!([s, kind, data]))
                .collect();
            mutations.insert(
                cid,
                json!({
                    "updated_at": st.updated_at,
                    "bytes": st.bytes,
                    "done": st.done,
                    "done_seq": st.done_seq,
                    "new_chunks": chunks_json,
                }),
            );
        }
    }

    Ok(json!({
        "count": count,
        "stale_ids": stale_ids,
        "unowned_ids": unowned_ids,
        "stream_errors": newly_errored,
        "mutations": Value::Object(mutations),
    }))
}

fn reassemble_stream(payload: &Value) -> OpsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let done = payload
        .get("done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut last_seq = 0i64;
    for f in &frames {
        let Some(arr) = f.as_array() else {
            continue;
        };
        let seq = arr.first().and_then(Value::as_i64).unwrap_or(0);
        let stream = arr.get(1).and_then(Value::as_str).unwrap_or("");
        let data = arr.get(2).and_then(Value::as_str).unwrap_or("");
        if stream == "stdout" {
            stdout.push_str(data);
        } else if stream == "stderr" {
            stderr.push_str(data);
        }
        if seq > last_seq {
            last_seq = seq;
        }
    }
    Ok(json!({
        "stdout": stdout,
        "stderr": stderr,
        "done": done,
        "last_seq": last_seq,
    }))
}

fn consume_command(payload: &Value) -> OpsResult<Value> {
    let Some(stream) = payload.get("stream").and_then(Value::as_object) else {
        return Ok(json!({
            "frames": [],
            "stream_done": false,
            "consumed_seq": 0,
            "bytes": 0,
            "popped_seqs": [],
        }));
    };
    let mut consumed_seq = stream
        .get("consumed_seq")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut bytes = stream.get("bytes").and_then(Value::as_i64).unwrap_or(0);
    let done_seq = stream.get("done_seq").and_then(Value::as_i64);
    let chunks_in = stream
        .get("chunks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut frames = Vec::new();
    let mut popped_seqs = Vec::new();
    let mut seq = consumed_seq + 1;
    while let Some(pair) = chunks_in.get(&seq.to_string()).and_then(Value::as_array) {
        let kind = pair.first().and_then(Value::as_str).unwrap_or("");
        let data = pair.get(1).and_then(Value::as_str).unwrap_or("");
        bytes -= data.len() as i64;
        frames.push(json!([seq, kind, data]));
        popped_seqs.push(json!(seq));
        consumed_seq = seq;
        seq += 1;
    }
    let stream_done = done_seq == Some(consumed_seq);
    Ok(json!({
        "frames": frames,
        "stream_done": stream_done,
        "consumed_seq": consumed_seq,
        "bytes": bytes,
        "popped_seqs": popped_seqs,
    }))
}

fn take_pending_plan(payload: &Value) -> OpsResult<Value> {
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let home = payload
        .get("home_tiers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let connected_window_s = payload
        .get("connected_window_s")
        .and_then(Value::as_f64)
        .unwrap_or(15.0);
    let command_ttl_s = payload
        .get("command_ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(90.0);
    let batch_limit = payload
        .get("command_batch_limit")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let proto_ver = payload
        .get("protocol_version")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let empty = Map::new();
    let agents = payload
        .get("agents")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let commands = payload
        .get("commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let online_ids: HashSet<&str> = agents
        .iter()
        .filter_map(|(aid, a)| {
            let aobj = a.as_object()?;
            let ls = aobj.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
            let au = aobj.get("user_id").and_then(Value::as_str).unwrap_or("");
            if now - ls < connected_window_s && au == user_id {
                Some(aid.as_str())
            } else {
                None
            }
        })
        .collect();

    let agent_obj = agents.get(agent_id).and_then(Value::as_object);
    let negotiated = agent_obj
        .and_then(|a| a.get("protocol_version"))
        .and_then(Value::as_i64)
        == Some(proto_ver);
    let active: HashSet<&str> = agent_obj
        .and_then(|a| a.get("active_command_ids"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut ordered: Vec<&Map<String, Value>> =
        commands.iter().filter_map(Value::as_object).collect();
    ordered.sort_by_key(|c| {
        let ct = c.get("type").and_then(Value::as_str).unwrap_or("");
        required_tier(ct, None) != Some("control")
    });

    let mut expired_ids: Vec<Value> = Vec::new();
    let mut withdrawn: Vec<Value> = Vec::new();
    let mut claimed: Vec<Value> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();

    for cmd in ordered {
        if cmd
            .get("event_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let cmd_id = cmd.get("id").and_then(Value::as_str).unwrap_or("");
        let cmd_type = cmd.get("type").and_then(Value::as_str).unwrap_or("");
        let ttl = cmd.get("ttl").and_then(Value::as_f64).filter(|&v| v != 0.0);
        let created_at = cmd.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
        let drop_on_settle =
            is_truthy(cmd.get("fire_and_forget")) || is_truthy(cmd.get("caller_detached"));

        if let Some(t) = ttl {
            if now - created_at > t
                && !command_active_snapshot(cmd, agents, now, connected_window_s)
            {
                expired_ids.push(json!({ "id": cmd_id, "pop": drop_on_settle }));
                continue;
            }
        }

        let cmd_user = cmd.get("user_id").and_then(Value::as_str).unwrap_or("");
        if cmd_user != user_id {
            continue;
        }
        let claimed_by = cmd
            .get("claimed_agent_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let target = cmd
            .get("target_agent_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let deliverable = if let Some(c) = claimed_by {
            c == agent_id
        } else if let Some(t) = target {
            t == agent_id
        } else {
            online_ids.len() == 1 && online_ids.contains(agent_id)
        };
        if !deliverable {
            continue;
        }

        let control = matches!(
            cmd_type,
            "egress_cancel" | "paper_build_cancel" | "resource_workspace_cancel_execution"
        );
        if pending.len() >= batch_limit {
            continue;
        }
        if negotiated
            && !control
            && (active.contains(cmd_id) || is_truthy(cmd.get("delivery_acknowledged")))
        {
            continue;
        }

        let params_obj = cmd.get("params").and_then(Value::as_object);
        let Some(t) = required_tier(cmd_type, params_obj) else {
            if claimed_by.is_none() {
                let err = format!(
                    "permission_denied: unknown command {cmd_type}; it was withdrawn before the device received it."
                );
                withdrawn.push(json!({
                    "id": cmd_id,
                    "error": err,
                    "pop": drop_on_settle,
                }));
            }
            continue;
        };
        if claimed_by.is_none() && t != "control" && !is_truthy(home.get(t)) {
            let err = format!(
                "permission_denied: {cmd_type} needs the {t} permission, which the Home \
                 no longer allows on this device; it was withdrawn before the device received it."
            );
            withdrawn.push(json!({
                "id": cmd_id,
                "error": err,
                "pop": drop_on_settle,
            }));
            continue;
        }

        let mut wire = Map::new();
        wire.insert("id".into(), Value::String(cmd_id.to_string()));
        wire.insert("type".into(), Value::String(cmd_type.to_string()));
        wire.insert(
            "params".into(),
            cmd.get("params").cloned().unwrap_or_else(|| json!({})),
        );
        wire.insert("home_tiers".into(), Value::Object(home.clone()));
        if let Some(t) = target {
            wire.insert("target_agent_id".into(), Value::String(t.to_string()));
        }
        let mut replay_expires_at: Option<f64> = None;
        if negotiated {
            wire.insert(
                "target_agent_id".into(),
                Value::String(agent_id.to_string()),
            );
            if let Some(t) = ttl {
                wire.insert("expires_at".into(), json!(created_at + t));
                wire.insert("deadline_enforced".into(), json!(true));
            } else {
                let exp = cmd
                    .get("replay_expires_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(now + command_ttl_s);
                replay_expires_at = Some(exp);
                wire.insert("expires_at".into(), json!(exp));
                wire.insert("deadline_enforced".into(), json!(false));
            }
        }
        claimed.push(json!({
            "id": cmd_id,
            "pop_fire_and_forget": is_truthy(cmd.get("fire_and_forget")),
            "replay_expires_at": replay_expires_at,
        }));
        pending.push(Value::Object(wire));
    }

    Ok(json!({
        "expired": expired_ids,
        "withdrawn": withdrawn,
        "claimed": claimed,
        "pending": pending,
    }))
}

fn expire_lost_agents_plan(payload: &Value) -> OpsResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let win_val = payload.get("connected_window_s").unwrap_or(&Value::Null);
    let window = win_val.as_f64().unwrap_or(15.0);
    let win_display = if let Some(i) = win_val.as_i64() {
        i.to_string()
    } else {
        window.to_string()
    };
    let empty = Map::new();
    let agents = payload
        .get("agents")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let commands = payload
        .get("commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut lost_agents: Vec<Value> = Vec::new();
    let mut owners: Vec<Value> = Vec::new();
    let mut settled_commands: Vec<Value> = Vec::new();
    let mut already_settled: HashSet<String> = HashSet::new();

    for (agent_id, agent_val) in agents {
        let Some(agent) = agent_val.as_object() else {
            continue;
        };
        let last_seen = agent
            .get("last_seen")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if now - last_seen < window {
            continue;
        }
        let conn_epoch = agent.get("connection_epoch");
        let lost_epoch = agent.get("lost_epoch");
        if lost_epoch == conn_epoch {
            continue;
        }
        lost_agents.push(json!({
            "agent_id": agent_id,
            "connection_epoch": conn_epoch.cloned().unwrap_or(Value::Null),
        }));
        let owner = agent.get("user_id").and_then(Value::as_str).unwrap_or("");
        owners.push(Value::String(owner.to_string()));
        let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
        let disp = if name.is_empty() {
            agent_id.as_str()
        } else {
            name
        };
        let label = format!("{disp} (agent {agent_id})");

        for cmd_val in &commands {
            let Some(cmd) = cmd_val.as_object() else {
                continue;
            };
            let cid = cmd.get("id").and_then(Value::as_str).unwrap_or("");
            if cmd
                .get("event_set")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || already_settled.contains(cid)
                || cmd.get("user_id").and_then(Value::as_str) != Some(owner)
            {
                continue;
            }
            let claimed = cmd
                .get("claimed_agent_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let target = cmd
                .get("target_agent_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let err = if claimed == Some(agent_id.as_str()) {
                format!(
                    "device_unavailable: device {label} stopped answering (no poll for \
                     {win_display} s) while it held this command. Its outcome is \
                     unknown; it was not retried on any device. Check the device before \
                     repeating the action."
                )
            } else if claimed.is_none() && target == Some(agent_id.as_str()) {
                format!(
                    "device_unavailable: device {label} went offline before it took this \
                     command; it was withdrawn and will not run."
                )
            } else {
                continue;
            };
            already_settled.insert(cid.to_string());
            let pop =
                is_truthy(cmd.get("fire_and_forget")) || is_truthy(cmd.get("caller_detached"));
            settled_commands.push(json!({
                "id": cid,
                "error": err,
                "pop": pop,
            }));
        }
    }

    Ok(json!({
        "lost_agents": lost_agents,
        "owners": owners,
        "settled_commands": settled_commands,
    }))
}

fn disconnect_credential_plan(payload: &Value) -> OpsResult<Value> {
    let key_id = payload.get("key_id").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    if key_id.is_empty() {
        return Ok(json!({ "removed_agents": [], "settled_commands": [] }));
    }
    let empty = Map::new();
    let agents = payload
        .get("agents")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let commands = payload
        .get("commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let removed: Vec<String> = agents
        .iter()
        .filter_map(|(aid, a)| {
            let aobj = a.as_object()?;
            if aobj.get("key_id").and_then(Value::as_str) == Some(key_id)
                && aobj.get("user_id").and_then(Value::as_str) == Some(user_id)
            {
                Some(aid.clone())
            } else {
                None
            }
        })
        .collect();
    let removed_set: HashSet<&str> = removed.iter().map(String::as_str).collect();
    let settled: Vec<String> = commands
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|cmd| {
            if cmd
                .get("event_set")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return None;
            }
            if cmd.get("user_id").and_then(Value::as_str).unwrap_or("") != user_id {
                return None;
            }
            let target = cmd
                .get("claimed_agent_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    cmd.get("target_agent_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })?;
            if removed_set.contains(target) {
                cmd.get("id").and_then(Value::as_str).map(String::from)
            } else {
                None
            }
        })
        .collect();

    Ok(json!({
        "removed_agents": removed,
        "settled_commands": settled,
    }))
}

fn settle_lost_claims_plan(payload: &Value) -> OpsResult<Value> {
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let active: HashSet<&str> = payload
        .get("active_command_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let commands = payload
        .get("commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let settled: Vec<String> = commands
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|cmd| {
            let cid = cmd.get("id").and_then(Value::as_str)?;
            if cmd.get("claimed_agent_id").and_then(Value::as_str) == Some(agent_id)
                && cmd.get("user_id").and_then(Value::as_str).unwrap_or("") == user_id
                && !active.contains(cid)
                && !cmd
                    .get("event_set")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                Some(cid.to_string())
            } else {
                None
            }
        })
        .collect();
    Ok(json!({ "settled_commands": settled }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_step_needs_gui_permission() {
        assert_eq!(required_tier("desktop_step", None), Some("gui"));
    }

    #[test]
    fn required_tier_matches_every_contract_command_and_param_override() {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../contracts/desktop_node_v1.schema.json"
        ))
        .expect("desktop_node_v1 contract JSON");
        let tiers = contract["x-command-tiers"]
            .as_object()
            .expect("x-command-tiers");
        for (cmd, expected) in tiers {
            let expected_str = expected.as_str().expect("tier string");
            assert_eq!(
                required_tier(cmd, None),
                Some(expected_str),
                "command {cmd} tier mismatch with desktop_node_v1.schema.json"
            );
        }
        let param_tiers = contract["x-command-param-tiers"]
            .as_object()
            .expect("x-command-param-tiers");
        for (cmd, spec) in param_tiers {
            let param_key = spec["param"].as_str().expect("param key");
            let values = spec["values"].as_object().expect("param values");
            for (param_val, expected) in values {
                let mut map = Map::new();
                map.insert(param_key.to_owned(), Value::String(param_val.clone()));
                assert_eq!(
                    required_tier(cmd, Some(&map)),
                    expected.as_str(),
                    "command {cmd}({param_key}={param_val}) tier mismatch"
                );
            }
        }
        assert_eq!(required_tier("unknown_custom_command", None), None);
    }

    #[test]
    fn take_pending_plan_fails_closed_on_unknown_commands_and_register_stores_rtt_ms() {
        let plan = dispatch(
            "desktop_bridge_take_pending_plan",
            &json!({
                "agent_id": "a1",
                "user_id": "7",
                "home_tiers": {"read": true, "write": true, "exec": true, "gui": true, "egress": true, "codex_login": true},
                "now": 200.0,
                "connected_window_s": 15.0,
                "command_ttl_s": 90.0,
                "command_batch_limit": 8,
                "protocol_version": 3,
                "agents": {
                    "a1": {"user_id": "7", "last_seen": 198.0, "protocol_version": 3, "active_command_ids": []}
                },
                "commands": [
                    {"id": "c_unknown_unclaimed", "type": "totally_unknown_op", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
                    {"id": "c_unknown_claimed", "type": "totally_unknown_op", "params": {}, "user_id": "7", "claimed_agent_id": "a1", "created_at": 199.0, "event_set": false},
                    {"id": "c_ax_tree", "type": "desktop_ax_tree", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
                ]
            }),
        )
        .unwrap();
        let pending_ids: Vec<&str> = plan["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(pending_ids, vec!["c_ax_tree"]);
        assert_eq!(plan["withdrawn"].as_array().unwrap().len(), 1);
        assert_eq!(plan["withdrawn"][0]["id"], json!("c_unknown_unclaimed"));
        assert!(plan["withdrawn"][0]["error"]
            .as_str()
            .unwrap()
            .contains("unknown command totally_unknown_op"));

        // register_agent_merge validates and stores non-negative rtt_ms.
        let reg_ok = dispatch(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": "a1", "user_id": "7", "key_id": "k1",
                "now": 100.0, "connected_window_s": 15.0, "prev": {},
                "meta": {"protocol_version": 3, "rtt_ms": 18}
            }),
        )
        .unwrap();
        assert_eq!(reg_ok["record"]["rtt_ms"], json!(18));

        // Subsequent non-reconnected poll without rtt_ms retains last measured rtt_ms.
        let reg_keep = dispatch(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": "a1", "user_id": "7", "key_id": "k1",
                "now": 105.0, "connected_window_s": 15.0,
                "prev": reg_ok["record"],
                "meta": {"protocol_version": 3}
            }),
        )
        .unwrap();
        assert_eq!(reg_keep["record"]["rtt_ms"], json!(18));

        // Invalid rtt_ms values are rejected (stored as null).
        for bad in [json!(-5), json!(1.5), json!(true), json!("12")] {
            let reg_bad = dispatch(
                "desktop_bridge_register_agent_merge",
                &json!({
                    "agent_id": "a1", "user_id": "7", "key_id": "k1",
                    "now": 106.0, "connected_window_s": 15.0,
                    "prev": reg_ok["record"],
                    "meta": {"protocol_version": 3, "rtt_ms": bad}
                }),
            )
            .unwrap();
            assert_eq!(reg_bad["record"]["rtt_ms"], Value::Null);
        }

        // Reconnect without rtt_ms clears stale rtt_ms.
        let reg_reconn = dispatch(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": "a1", "user_id": "7", "key_id": "k1",
                "now": 200.0, "connected_window_s": 15.0,
                "prev": reg_ok["record"],
                "meta": {"protocol_version": 3}
            }),
        )
        .unwrap();
        assert_eq!(reg_reconn["reconnected"], json!(true));
        assert_eq!(reg_reconn["record"]["rtt_ms"], Value::Null);
    }

    #[test]
    fn take_pending_plan_prioritizes_control_enforces_ttl_tiers_batch_and_ack_dedup() {
        let payload = json!({
            "agent_id": "a1",
            "user_id": "7",
            "home_tiers": {"read": true, "write": false, "exec": false, "gui": false, "egress": false, "codex_login": false},
            "now": 200.0,
            "connected_window_s": 15.0,
            "command_ttl_s": 90.0,
            "command_batch_limit": 3,
            "protocol_version": 3,
            "agents": {
                "a1": {
                    "user_id": "7",
                    "last_seen": 195.0,
                    "protocol_version": 3,
                    "active_command_ids": ["c_active_ttl", "c_active_skip"],
                }
            },
            "commands": [
                // Normal read command with TTL
                {"id": "c_read", "type": "desktop_list_files", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 180.0, "ttl": 60.0, "event_set": false},
                // Expired inactive command (fire_and_forget -> pop=true)
                {"id": "c_expired", "type": "desktop_list_files", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 100.0, "ttl": 50.0, "fire_and_forget": true, "event_set": false},
                // Past TTL BUT actively running on live a1 -> must NOT expire (and skipped for redelivery as active)
                {"id": "c_active_ttl", "type": "desktop_list_files", "params": {}, "user_id": "7", "claimed_agent_id": "a1", "created_at": 100.0, "ttl": 50.0, "event_set": false},
                // Already delivery_acknowledged -> skipped on protocol v3
                {"id": "c_acked", "type": "desktop_list_files", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "delivery_acknowledged": true, "event_set": false},
                // desktop_system_info with type=kill requires exec -> withdrawn!
                {"id": "c_kill_denied", "type": "desktop_system_info", "params": {"type": "kill"}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
                // Control cancel sorts FIRST and delivers even when active/other tiers disabled
                {"id": "c_cancel", "type": "egress_cancel", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
                // Unaddressed command deliverable when sole online agent
                {"id": "c_sole", "type": "desktop_read_file", "params": {}, "user_id": "7", "created_at": 199.0, "event_set": false},
                // Exceeds batch_limit (3)
                {"id": "c_overflow", "type": "desktop_read_file", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
                // Different user -> ignored
                {"id": "c_other_user", "type": "desktop_list_files", "params": {}, "user_id": "99", "target_agent_id": "a1", "created_at": 199.0, "event_set": false},
            ]
        });

        let plan = dispatch("desktop_bridge_take_pending_plan", &payload).unwrap();
        let pending_ids: Vec<&str> = plan["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(pending_ids, vec!["c_cancel", "c_read", "c_sole"]);
        assert_eq!(plan["pending"][1]["deadline_enforced"], json!(true));
        assert_eq!(plan["pending"][1]["expires_at"], json!(240.0));
        assert_eq!(plan["pending"][2]["deadline_enforced"], json!(false));
        assert_eq!(plan["pending"][2]["expires_at"], json!(290.0));

        assert_eq!(plan["expired"], json!([{"id": "c_expired", "pop": true}]));
        assert_eq!(plan["withdrawn"].as_array().unwrap().len(), 1);
        assert_eq!(plan["withdrawn"][0]["id"], json!("c_kill_denied"));
        assert!(plan["withdrawn"][0]["error"]
            .as_str()
            .unwrap()
            .contains("needs the exec permission"));
    }

    #[test]
    fn stream_limits_resolution_sweep_consume_and_reassembly() {
        // Validate stream limits boundaries.
        assert_eq!(
            dispatch(
                "desktop_bridge_validate_stream_limits",
                &json!({"stream_limits": null})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            dispatch(
                "desktop_bridge_validate_stream_limits",
                &json!({"stream_limits": {"bytes": 1024, "frames": 10, "frame_bytes": 256}}),
            )
            .unwrap(),
            Value::Null
        );
        for bad in [
            json!("nope"),
            json!({"bytes": 0, "frames": 10, "frame_bytes": 256}),
            json!({"bytes": 1024, "frames": 4097, "frame_bytes": 256}),
            json!({"bytes": 1024, "frames": 10}),
        ] {
            assert_eq!(
                dispatch(
                    "desktop_bridge_validate_stream_limits",
                    &json!({"stream_limits": bad})
                )
                .unwrap(),
                json!("Invalid desktop stream limits")
            );
        }

        // Validate timeout rejects negative, boolean, and non-numeric values.
        assert_eq!(
            dispatch("desktop_bridge_validate_timeout", &json!({"timeout": null})).unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch("desktop_bridge_validate_timeout", &json!({"timeout": 0.0})).unwrap(),
            json!(true)
        );
        for bad_t in [json!(-1.0), json!(true), json!("10")] {
            assert!(dispatch(
                "desktop_bridge_validate_timeout",
                &json!({"timeout": bad_t})
            )
            .unwrap_err()
            .message
            .contains("nonnegative and finite"));
        }

        // Resolve streams enforces ownership, stale sweep, dedup, frame_bytes/total bytes/max frames, and done.
        let plan = dispatch(
            "desktop_bridge_resolve_streams_plan",
            &json!({
                "frames": [
                    {"cmd_id": "s_ok", "seq": 1, "stream": "stdout", "data": "ab"},
                    {"cmd_id": "s_ok", "seq": 1, "stream": "stdout", "data": "ab"},
                    {"cmd_id": "s_ok", "seq": 2, "stream": "stderr", "data": "cd", "done": true},
                    {"cmd_id": "s_frame_cap", "seq": 1, "stream": "stdout", "data": "a"},
                    {"cmd_id": "s_frame_cap", "seq": 2, "stream": "stdout", "data": "b"},
                    {"cmd_id": "s_byte_cap", "seq": 1, "stream": "stdout", "data": "123"},
                    {"cmd_id": "s_byte_cap", "seq": 2, "stream": "stdout", "data": "456"},
                    {"cmd_id": "s_unowned", "seq": 1, "stream": "stdout", "data": "x"},
                ],
                "agent_id": "a1",
                "user_id": "7",
                "now": 300.0,
                "connected_window_s": 15.0,
                "command_ttl_s": 90.0,
                "streams": {
                    "s_stale": {"updated_at": 100.0, "bytes": 4, "chunk_seqs": [1]},
                },
                "commands": {
                    "s_ok": {"id": "s_ok", "type": "desktop_run_command", "user_id": "7", "claimed_agent_id": "a1", "event_set": false, "stream_limits": {"bytes": 10, "frames": 4, "frame_bytes": 4}},
                    "s_frame_cap": {"id": "s_frame_cap", "type": "desktop_run_command", "user_id": "7", "claimed_agent_id": "a1", "event_set": false, "stream_limits": {"bytes": 100, "frames": 1, "frame_bytes": 10}},
                    "s_byte_cap": {"id": "s_byte_cap", "type": "desktop_run_command", "user_id": "7", "claimed_agent_id": "a1", "event_set": false, "stream_limits": {"bytes": 5, "frames": 10, "frame_bytes": 4}},
                    "s_unowned": {"id": "s_unowned", "type": "desktop_run_command", "user_id": "7", "claimed_agent_id": "a2", "event_set": false},
                    "s_stale": {"id": "s_stale", "type": "desktop_run_command", "user_id": "7", "claimed_agent_id": "a1", "event_set": true},
                },
                "agents": {},
            }),
        )
        .unwrap();
        assert_eq!(plan["count"], json!(4));
        assert_eq!(plan["stale_ids"], json!(["s_stale"]));
        assert_eq!(plan["unowned_ids"], json!(["s_unowned"]));
        assert_eq!(plan["stream_errors"], json!(["s_frame_cap", "s_byte_cap"]));
        assert_eq!(plan["mutations"]["s_ok"]["done"], json!(true));
        assert_eq!(plan["mutations"]["s_ok"]["done_seq"], json!(2));
        assert_eq!(plan["mutations"]["s_ok"]["bytes"], json!(4));

        // Consume contiguous frames stops at gap and tracks remaining bytes.
        let consumed = dispatch(
            "desktop_bridge_consume_command",
            &json!({
                "stream": {
                    "consumed_seq": 0,
                    "bytes": 7,
                    "done_seq": 3,
                    "chunks": {"1": ["stdout", "hi"], "2": ["stderr", "!!"], "4": ["stdout", "gap"]},
                }
            }),
        )
        .unwrap();
        assert_eq!(consumed["consumed_seq"], json!(2));
        assert_eq!(consumed["bytes"], json!(3));
        assert_eq!(consumed["stream_done"], json!(false));
        assert_eq!(consumed["popped_seqs"], json!([1, 2]));

        let reassembled = dispatch(
            "desktop_bridge_reassemble_stream",
            &json!({"frames": consumed["frames"], "done": true}),
        )
        .unwrap();
        assert_eq!(
            reassembled,
            json!({"stdout": "hi", "stderr": "!!", "done": true, "last_seq": 2})
        );

        // Standalone sweep_streams_plan preserves active streams and sweeps inactive expired ones.
        let sweep = dispatch(
            "desktop_bridge_sweep_streams_plan",
            &json!({
                "now": 500.0,
                "connected_window_s": 15.0,
                "command_ttl_s": 60.0,
                "streams": {
                    "active_s": {"updated_at": 100.0},
                    "dead_s": {"updated_at": 100.0},
                },
                "commands": {
                    "active_s": {"id": "active_s", "user_id": "7", "claimed_agent_id": "a1", "ttl": 60.0, "event_set": false},
                    "dead_s": {"id": "dead_s", "user_id": "7", "claimed_agent_id": "a1", "ttl": 60.0, "event_set": false},
                },
                "agents": {
                    "a1": {"user_id": "7", "last_seen": 495.0, "active_command_ids": ["active_s"]},
                },
            }),
        )
        .unwrap();
        assert_eq!(sweep["stale_ids"], json!(["dead_s"]));
    }

    #[test]
    fn device_matching_addressing_permissions_registration_and_recovery_plans() {
        let agents = json!([
            {"agent_id": "a1", "name": "Studio", "online": true, "user_id": "7", "system": {"os": "macos", "release": "14", "arch": "arm64", "shells": {"available": ["sh"], "default": "sh"}}},
            {"agent_id": "a2", "name": "studio", "online": false, "user_id": "7", "platform": "linux"},
            {"agent_id": "a3", "name": "Build", "online": true, "user_id": "7"},
        ]);

        // Exact agent_id wins over casefolded name ambiguity.
        assert_eq!(
            dispatch(
                "desktop_bridge_match_devices",
                &json!({"agents": agents, "selector": "a1"})
            )
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            dispatch(
                "desktop_bridge_match_devices",
                &json!({"agents": agents, "selector": "STUDIO"})
            )
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
            2
        );

        let ambig = dispatch(
            "desktop_bridge_resolve_device_target",
            &json!({"agents": agents, "selector": "studio"}),
        )
        .unwrap();
        assert!(ambig["error"]
            .as_str()
            .unwrap()
            .contains("Several of your devices match"));

        let offline = dispatch(
            "desktop_bridge_resolve_device_target",
            &json!({"agents": agents, "selector": "a2"}),
        )
        .unwrap();
        assert!(offline["error"].as_str().unwrap().contains("is offline"));

        let missing = dispatch(
            "desktop_bridge_resolve_device_target",
            &json!({"agents": agents, "selector": "nope"}),
        )
        .unwrap();
        assert!(missing["error"]
            .as_str()
            .unwrap()
            .contains("None of your devices"));

        let ok_target = dispatch(
            "desktop_bridge_resolve_device_target",
            &json!({"agents": agents, "selector": "Build"}),
        )
        .unwrap();
        assert_eq!(ok_target["error"], Value::Null);
        assert_eq!(ok_target["agent"]["agent_id"], json!("a3"));

        // Addressing enqueue error refuses ambiguous multi-online without target or offline target.
        let online_pair = json!([
            {"agent_id": "a1", "name": "Studio", "user_id": "7"},
            {"agent_id": "a3", "name": "Build", "user_id": "7"},
        ]);
        assert!(dispatch(
            "desktop_bridge_addressing_enqueue_error",
            &json!({"user_id": "7", "online_agents": online_pair}),
        )
        .unwrap()
        .as_str()
        .unwrap()
        .contains("2 of your desktop devices are online"));
        assert!(dispatch(
            "desktop_bridge_addressing_enqueue_error",
            &json!({"user_id": "7", "target_agent_id": "a9", "online_agents": online_pair}),
        )
        .unwrap()
        .as_str()
        .unwrap()
        .contains("is not online"));
        assert_eq!(
            dispatch(
                "desktop_bridge_addressing_enqueue_error",
                &json!({"user_id": "7", "target_agent_id": "a1", "online_agents": online_pair}),
            )
            .unwrap(),
            Value::Null
        );

        // Permission refusal checks both device capabilities AND home ceiling.
        let dev_denied = dispatch(
            "desktop_bridge_permission_refusal",
            &json!({
                "cmd_type": "desktop_write_file",
                "agent": {"agent_id": "a1", "name": "Studio", "capabilities": {"write": false}},
                "home_tiers": {"read": true, "write": true},
            }),
        )
        .unwrap();
        assert!(dev_denied
            .as_str()
            .unwrap()
            .contains("which device Studio (agent a1) has not granted"));

        let home_denied = dispatch(
            "desktop_bridge_permission_refusal",
            &json!({
                "cmd_type": "desktop_write_file",
                "agent": {"agent_id": "a1", "name": "Studio", "capabilities": {"write": true}},
                "home_tiers": {"read": true, "write": false},
            }),
        )
        .unwrap();
        assert!(home_denied
            .as_str()
            .unwrap()
            .contains("which this Home does not allow"));

        assert_eq!(
            dispatch(
                "desktop_bridge_permission_refusal",
                &json!({
                    "cmd_type": "desktop_write_file",
                    "agent": {"agent_id": "a1", "name": "Studio", "capabilities": {"write": true}},
                    "home_tiers": {"read": true, "write": true},
                }),
            )
            .unwrap(),
            Value::Null
        );

        // Register agent merge increments connection_epoch on reconnect and filters foreign observations.
        let reg = dispatch(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": "a1",
                "user_id": "7",
                "key_id": "k1",
                "now": 100.0,
                "connected_window_s": 15.0,
                "prev": {"user_id": "7", "last_seen": 50.0, "connection_epoch": 2, "registered_at": 10.0, "name": "Old"},
                "meta": {
                    "protocol_version": 3,
                    "kind": "computer",
                    "network_observations": [
                        {"source_node_id": "a1", "rtt_ms": 4},
                        {"source_node_id": "spoofed", "rtt_ms": 1},
                    ],
                    "system": {"os": "linux", "shells": {"available": ["sh"], "default": "sh"}},
                },
            }),
        )
        .unwrap();
        assert_eq!(reg["reconnected"], json!(true));
        assert_eq!(reg["record"]["connection_epoch"], json!(3));
        assert_eq!(reg["record"]["registered_at"], json!(10.0));
        assert_eq!(reg["record"]["name"], json!("Old"));
        assert_eq!(
            reg["record"]["network_observations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Attach existing check, expire lost agents, disconnect credential, and settle lost claims.
        assert_eq!(
            dispatch(
                "desktop_bridge_attach_existing_check",
                &json!({"cmd": {"user_id": "7", "type": "desktop_read_file", "target_agent_id": "a1"}, "user_id": "7", "cmd_type": "desktop_write_file", "target_agent_id": "a1"}),
            )
            .unwrap()["ok"],
            json!(false)
        );
        let lost = dispatch(
            "desktop_bridge_expire_lost_agents_plan",
            &json!({
                "now": 200.0,
                "connected_window_s": 15,
                "agents": {
                    "a1": {"user_id": "7", "name": "Studio", "last_seen": 100.0, "connection_epoch": 2},
                },
                "commands": [
                    {"id": "c_held", "user_id": "7", "claimed_agent_id": "a1", "event_set": false},
                    {"id": "c_queued", "user_id": "7", "target_agent_id": "a1", "event_set": false},
                ],
            }),
        )
        .unwrap();
        assert_eq!(lost["lost_agents"].as_array().unwrap().len(), 1);
        assert_eq!(lost["settled_commands"].as_array().unwrap().len(), 2);
        assert!(lost["settled_commands"][0]["error"]
            .as_str()
            .unwrap()
            .contains("while it held this command"));
        assert!(lost["settled_commands"][1]["error"]
            .as_str()
            .unwrap()
            .contains("went offline before it took this command"));

        let disc = dispatch(
            "desktop_bridge_disconnect_credential_plan",
            &json!({
                "key_id": "k1",
                "user_id": "7",
                "agents": {"a1": {"key_id": "k1", "user_id": "7"}, "a2": {"key_id": "k2", "user_id": "7"}},
                "commands": [{"id": "c1", "user_id": "7", "claimed_agent_id": "a1", "event_set": false}],
            }),
        )
        .unwrap();
        assert_eq!(disc["removed_agents"], json!(["a1"]));
        assert_eq!(disc["settled_commands"], json!(["c1"]));

        let claims = dispatch(
            "desktop_bridge_settle_lost_claims_plan",
            &json!({
                "agent_id": "a1",
                "user_id": "7",
                "active_command_ids": ["c_keep"],
                "commands": [
                    {"id": "c_keep", "user_id": "7", "claimed_agent_id": "a1", "event_set": false},
                    {"id": "c_drop", "user_id": "7", "claimed_agent_id": "a1", "event_set": false},
                ],
            }),
        )
        .unwrap();
        assert_eq!(claims["settled_commands"], json!(["c_drop"]));
    }

    #[test]
    fn format_result_system_facts_and_device_summaries_render_all_variants() {
        // System facts rejects default shell absent from available list.
        assert_eq!(
            dispatch(
                "desktop_bridge_system_facts",
                &json!({"value": {"os": "linux", "shells": {"available": ["sh"], "default": "powershell"}}}),
            )
            .unwrap(),
            Value::Null
        );
        let projected = dispatch(
            "desktop_bridge_system_facts",
            &json!({"value": {"os": "linux", "release": "6.8", "extra": "dropped", "shells": {"available": ["sh"], "default": "sh"}}}),
        )
        .unwrap();
        assert_eq!(projected["os"], json!("linux"));
        assert!(projected.get("extra").is_none());

        // Sanitize protocol features keeps only contract-declared nonnegative integers.
        let feats = dispatch(
            "desktop_bridge_sanitize_protocol_features",
            &json!({"value": {"unknown_feature": 1, "bad": -1}}),
        )
        .unwrap();
        assert_eq!(feats, json!({}));

        // Format result variants: null, error, screenshot, desktop_run_command, project_list_dir, array.
        assert_eq!(
            dispatch(
                "desktop_bridge_format_result",
                &json!({"cmd_type": "x", "result": null})
            )
            .unwrap(),
            json!("(no output)")
        );
        assert_eq!(
            dispatch(
                "desktop_bridge_format_result",
                &json!({"cmd_type": "x", "result": {"error": "boom"}})
            )
            .unwrap(),
            json!("Error: boom")
        );
        let shot = dispatch(
            "desktop_bridge_format_result",
            &json!({"cmd_type": "desktop_screenshot", "result": {"base64": "AAAA", "format": "png", "width": 800, "height": 600, "real_width": 1600, "real_height": 1200, "size_bytes": 4096}}),
        )
        .unwrap();
        assert_eq!(shot["__screenshot__"], json!(true));
        assert_eq!(shot["dataUrl"], json!("data:image/png;base64,AAAA"));
        assert!(shot["_text_fallback"]
            .as_str()
            .unwrap()
            .contains("screen 1600×1200"));

        let cmd_out = dispatch(
            "desktop_bridge_format_result",
            &json!({"cmd_type": "desktop_run_command", "result": {"stdout": "ok", "stdout_truncated": 150000, "stderr": "warn", "stderr_truncated": 25000, "exit_code": 0}}),
        )
        .unwrap();
        let text = cmd_out.as_str().unwrap();
        assert!(text.contains("stdout: ok"));
        assert!(text.contains("150,000 chars total"));
        assert!(text.contains("25,000 chars total"));
        assert!(text.contains("exit_code: 0"));

        let dir_out = dispatch(
            "desktop_bridge_format_result",
            &json!({"cmd_type": "project_list_dir", "result": {"path": "src", "entries": [{"name": "sub", "type": "dir"}, {"name": "lnk", "type": "symlink"}, {"name": "f.rs", "type": "file", "size": 42}], "truncated": true}}),
        )
        .unwrap();
        assert!(dir_out.as_str().unwrap().contains("lnk [symlink]"));
        assert!(dir_out.as_str().unwrap().contains("listing truncated"));

        let arr_out = dispatch(
            "desktop_bridge_format_result",
            &json!({"cmd_type": "x", "result": [{"name": "dir", "is_dir": true}, {"name": "file", "size": 10}]}),
        )
        .unwrap();
        assert_eq!(arr_out, json!("[DIR] dir\n[FILE] file  (10 bytes)"));

        // Device summary & listing.
        assert_eq!(
            dispatch("desktop_bridge_devices_listing", &json!({"agents": []})).unwrap(),
            json!("None of your devices is online.")
        );
        let summary = dispatch(
            "desktop_bridge_device_summary",
            &json!({"agent": {"agent_id": "a1", "name": "Box", "platform": "linux"}}),
        )
        .unwrap();
        assert!(summary.as_str().unwrap().contains("older agent"));
    }

    #[test]
    fn stream_frame_ingest_saturates_byte_accounting_without_overflow_bypass() {
        let res = dispatch(
            "desktop_bridge_resolve_streams_plan",
            &json!({
                "agent_id": "agent-1",
                "user_id": "7",
                "now": 100.0,
                "agents": {
                    "agent-1": { "last_seen": 100.0 }
                },
                "commands": {
                    "cmd-1": {
                        "claimed_agent_id": "agent-1",
                        "user_id": "7",
                        "created_at": 90.0,
                        "stream_limits": {
                            "frame_bytes": 1024,
                            "bytes": 4096,
                            "frames": 100
                        }
                    }
                },
                "streams": {
                    "cmd-1": {
                        "consumed_seq": 0,
                        "bytes": usize::MAX,
                        "chunk_seqs": [],
                        "updated_at": 95.0,
                        "done": false,
                        "done_seq": null
                    }
                },
                "frames": [
                    {
                        "cmd_id": "cmd-1",
                        "seq": 1,
                        "stream": "stdout",
                        "data": "hello"
                    }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res["stream_errors"], json!(["cmd-1"]));
        assert_eq!(res["count"], json!(0));
    }
}

//! Pure-Rust JSON Schema Draft 2020-12 validators for the four `packages/tofu-front-rs/host/src/desktop_domain/` contracts:
//! - `contracts/desktop_bridge_v3.schema.json` (`SystemFacts`)
//! - `contracts/device_routing_v1.schema.json` (`device_policy`)
//! - `contracts/device_waits_v1.schema.json` (`device_waits`)
//! - `contracts/desktop_node_registry_v1.schema.json` (`node_registry`)

use serde_json::{Map, Value};
use std::collections::HashSet;

use crate::error::{OpsError, OpsResult};

#[derive(Debug)]
struct SchemaErr {
    path: Vec<String>,
    msg: String,
}

impl SchemaErr {
    fn new(path: &[String], msg: impl Into<String>) -> Self {
        Self {
            path: path.to_vec(),
            msg: msg.into(),
        }
    }

    fn format(&self, domain: &str, def_name: &str) -> OpsError {
        let location = if self.path.is_empty() {
            def_name.to_string()
        } else {
            self.path.join(".")
        };
        OpsError::value_error(format!(
            "Invalid {domain} {def_name} ({location}): {}",
            self.msg
        ))
    }
}

type SRes = Result<(), SchemaErr>;

fn is_sentinel(v: &Value) -> bool {
    if let Some(obj) = v.as_object() {
        if obj.len() == 1
            && (obj.contains_key("__nonjson__")
                || obj.contains_key("__nonfinite__")
                || obj.contains_key("__cycle__"))
        {
            return true;
        }
    }
    false
}

fn as_obj<'a>(v: &'a Value, path: &[String]) -> Result<&'a Map<String, Value>, SchemaErr> {
    if is_sentinel(v) {
        return Err(SchemaErr::new(path, "value is not of type 'object'"));
    }
    v.as_object()
        .ok_or_else(|| SchemaErr::new(path, "value is not of type 'object'"))
}

fn check_required(obj: &Map<String, Value>, keys: &[&str], path: &[String]) -> SRes {
    for &k in keys {
        if !obj.contains_key(k) {
            return Err(SchemaErr::new(
                path,
                format!("'{k}' is a required property"),
            ));
        }
    }
    Ok(())
}

fn check_no_additional(obj: &Map<String, Value>, allowed: &[&str], path: &[String]) -> SRes {
    for k in obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(SchemaErr::new(
                path,
                format!("Additional properties are not allowed ('{k}' was unexpected)"),
            ));
        }
    }
    Ok(())
}

fn push(path: &[String], seg: impl Into<String>) -> Vec<String> {
    let mut out = path.to_vec();
    out.push(seg.into());
    out
}

fn check_bool(v: &Value, path: &[String]) -> SRes {
    if v.is_boolean() {
        Ok(())
    } else {
        Err(SchemaErr::new(path, "value is not of type 'boolean'"))
    }
}

fn check_const_true(v: &Value, path: &[String]) -> SRes {
    if v.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(SchemaErr::new(path, "True was expected"))
    }
}

fn check_const_i64(v: &Value, expected: i64, path: &[String]) -> SRes {
    if v.as_i64() == Some(expected) {
        Ok(())
    } else {
        Err(SchemaErr::new(path, format!("{expected} was expected")))
    }
}

fn check_int_min(v: &Value, min: i64, path: &[String]) -> SRes {
    let n = if let Some(i) = v.as_i64() {
        i
    } else if let Some(u) = v.as_u64() {
        if u <= i64::MAX as u64 {
            u as i64
        } else {
            return Ok(());
        }
    } else {
        return Err(SchemaErr::new(path, "value is not of type 'integer'"));
    };
    if n < min {
        return Err(SchemaErr::new(
            path,
            format!("{n} is less than the minimum of {min}"),
        ));
    }
    Ok(())
}

fn check_num_min(v: &Value, min: f64, path: &[String]) -> SRes {
    if v.is_boolean() {
        return Err(SchemaErr::new(path, "value is not of type 'number'"));
    }
    let Some(n) = v.as_f64() else {
        return Err(SchemaErr::new(path, "value is not of type 'number'"));
    };
    if !n.is_finite() {
        return Err(SchemaErr::new(path, "value is not a finite number"));
    }
    if n < min {
        return Err(SchemaErr::new(
            path,
            format!("{n} is less than the minimum of {min}"),
        ));
    }
    Ok(())
}

fn check_str_bounds<'a>(
    v: &'a Value,
    min_len: Option<usize>,
    max_len: Option<usize>,
    path: &[String],
) -> Result<&'a str, SchemaErr> {
    let Some(s) = v.as_str() else {
        return Err(SchemaErr::new(path, "value is not of type 'string'"));
    };
    let len = s.chars().count();
    if let Some(min) = min_len {
        if len < min {
            return Err(SchemaErr::new(path, "string is too short"));
        }
    }
    if let Some(max) = max_len {
        if len > max {
            return Err(SchemaErr::new(path, "string is too long"));
        }
    }
    Ok(s)
}

fn check_str_enum(v: &Value, allowed: &[&str], path: &[String]) -> SRes {
    let Some(s) = v.as_str() else {
        return Err(SchemaErr::new(
            path,
            format!("value is not one of {:?}", allowed),
        ));
    };
    if allowed.contains(&s) {
        Ok(())
    } else {
        Err(SchemaErr::new(
            path,
            format!("'{s}' is not one of {:?}", allowed),
        ))
    }
}

fn is_hex_lower(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn is_hex_upper(b: u8) -> bool {
    b.is_ascii_digit() || (b'A'..=b'F').contains(&b)
}

pub fn is_valid_node_id_str(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn is_valid_fingerprint_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 9
        && bytes[4] == b'-'
        && bytes[..4].iter().all(|&b| is_hex_upper(b))
        && bytes[5..].iter().all(|&b| is_hex_upper(b))
}

fn is_valid_hex_lower_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(is_hex_lower)
}

fn is_valid_pairing_id(s: &str) -> bool {
    s.strip_prefix("pr-")
        .is_some_and(|rest| is_valid_hex_lower_len(rest, 32))
}

fn is_valid_pairing_key(s: &str) -> bool {
    let Some((prefix, rest)) = s.split_once(':') else {
        return false;
    };
    !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) && is_valid_pairing_id(rest)
}

// ── 1. desktop_bridge_v3.schema.json (SystemFacts) ──────────────────────────

pub fn is_valid_system_facts(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if is_sentinel(v) {
        return false;
    }
    let Some(os) = obj.get("os").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(os, "windows" | "macos" | "linux") {
        return false;
    }
    for (field, max) in [("release", 128usize), ("version", 256), ("arch", 64)] {
        if let Some(val) = obj.get(field) {
            let Some(s) = val.as_str() else {
                return false;
            };
            if s.chars().count() > max {
                return false;
            }
        }
    }
    let Some(shells) = obj.get("shells").and_then(Value::as_object) else {
        return false;
    };
    let Some(avail) = shells.get("available").and_then(Value::as_array) else {
        return false;
    };
    if avail.is_empty() || avail.len() > 3 {
        return false;
    }
    let mut seen = HashSet::new();
    for item in avail {
        let Some(s) = item.as_str() else {
            return false;
        };
        if !matches!(s, "sh" | "powershell" | "cmd") || !seen.insert(s) {
            return false;
        }
    }
    let Some(default_shell) = shells.get("default").and_then(Value::as_str) else {
        return false;
    };
    matches!(default_shell, "sh" | "powershell" | "cmd")
}

// ── 2. device_routing_v1.schema.json (device_policy) ────────────────────────

const TIER_KEYS: &[&str] = &["read", "write", "exec", "gui", "egress", "codex_login"];
const CEILING_KEYS: &[&str] = &["write", "exec", "gui", "egress", "codex_login"];
const KIND_KEYS: &[&str] = &["computer", "server", "browser"];
const EXEC_RECONCILE: &[&str] = &["applied", "refused", "unavailable", "not_split"];

fn dp_tiers(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, TIER_KEYS, path)?;
    check_no_additional(obj, TIER_KEYS, path)?;
    for &k in TIER_KEYS {
        check_bool(&obj[k], &push(path, k))?;
    }
    Ok(())
}

fn dp_ceiling(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, CEILING_KEYS, path)?;
    check_no_additional(obj, CEILING_KEYS, path)?;
    for &k in CEILING_KEYS {
        check_bool(&obj[k], &push(path, k))?;
    }
    Ok(())
}

fn dp_node_id(v: &Value, path: &[String]) -> SRes {
    check_str_bounds(v, Some(1), Some(256), path).map(|_| ())
}

fn dp_nullable_node_id(v: &Value, path: &[String]) -> SRes {
    if v.is_null() {
        return Ok(());
    }
    dp_node_id(v, path)
}

fn dp_defaults(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, KIND_KEYS, path)?;
    check_no_additional(obj, KIND_KEYS, path)?;
    for &k in KIND_KEYS {
        dp_nullable_node_id(&obj[k], &push(path, k))?;
    }
    Ok(())
}

fn dp_policy_record(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["version", "owner", "ceilings", "defaults"], path)?;
    check_no_additional(
        obj,
        &[
            "version",
            "owner",
            "ceilings",
            "defaults",
            "last_ceiling_write",
        ],
        path,
    )?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    check_int_min(&obj["owner"], 1, &push(path, "owner"))?;
    let c_path = push(path, "ceilings");
    let ceilings = as_obj(&obj["ceilings"], &c_path)?;
    if ceilings.len() > 4096 {
        return Err(SchemaErr::new(&c_path, "too many properties (max 4096)"));
    }
    for (k, val) in ceilings {
        let len = k.chars().count();
        if len == 0 || len > 256 {
            return Err(SchemaErr::new(&c_path, "invalid property name length"));
        }
        dp_ceiling(val, &push(&c_path, k))?;
    }
    dp_defaults(&obj["defaults"], &push(path, "defaults"))?;
    if let Some(lcw) = obj.get("last_ceiling_write") {
        dp_node_id(lcw, &push(path, "last_ceiling_write"))?;
    }
    Ok(())
}

fn dp_device_permissions(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(
        obj,
        &["node_id", "home", "device", "effective", "rev"],
        path,
    )?;
    check_no_additional(
        obj,
        &["node_id", "home", "device", "effective", "rev"],
        path,
    )?;
    dp_node_id(&obj["node_id"], &push(path, "node_id"))?;
    dp_tiers(&obj["home"], &push(path, "home"))?;
    let dev = &obj["device"];
    if !dev.is_null() {
        dp_tiers(dev, &push(path, "device"))?;
    }
    dp_tiers(&obj["effective"], &push(path, "effective"))?;
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    Ok(())
}

fn dp_permissions_listing(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["permissions", "rev", "liveness_window_s"], path)?;
    check_no_additional(obj, &["permissions", "rev", "liveness_window_s"], path)?;
    let p_path = push(path, "permissions");
    let perms = as_obj(&obj["permissions"], &p_path)?;
    for (k, val) in perms {
        dp_device_permissions(val, &push(&p_path, k))?;
    }
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    check_const_i64(
        &obj["liveness_window_s"],
        15,
        &push(path, "liveness_window_s"),
    )?;
    Ok(())
}

fn dp_ceiling_request(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["tiers", "expected_revision"], path)?;
    check_no_additional(obj, &["tiers", "expected_revision"], path)?;
    check_int_min(
        &obj["expected_revision"],
        0,
        &push(path, "expected_revision"),
    )?;
    let t_path = push(path, "tiers");
    let tiers = as_obj(&obj["tiers"], &t_path)?;
    check_no_additional(tiers, TIER_KEYS, &t_path)?;
    if let Some(read_val) = tiers.get("read") {
        check_const_true(read_val, &push(&t_path, "read"))?;
    }
    for &k in CEILING_KEYS {
        if let Some(val) = tiers.get(k) {
            check_bool(val, &push(&t_path, k))?;
        }
    }
    Ok(())
}

fn dp_ceiling_response(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["node_id", "home", "device", "effective", "rev", "execution"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    dp_node_id(&obj["node_id"], &push(path, "node_id"))?;
    dp_tiers(&obj["home"], &push(path, "home"))?;
    if !obj["device"].is_null() {
        dp_tiers(&obj["device"], &push(path, "device"))?;
    }
    dp_tiers(&obj["effective"], &push(path, "effective"))?;
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    check_str_enum(&obj["execution"], EXEC_RECONCILE, &push(path, "execution"))?;
    Ok(())
}

fn dp_defaults_request(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_no_additional(obj, KIND_KEYS, path)?;
    for &k in KIND_KEYS {
        if let Some(val) = obj.get(k) {
            dp_nullable_node_id(val, &push(path, k))?;
        }
    }
    Ok(())
}

fn dp_defaults_write_response(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["defaults", "rev", "execution"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    dp_defaults(&obj["defaults"], &push(path, "defaults"))?;
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    check_str_enum(&obj["execution"], EXEC_RECONCILE, &push(path, "execution"))?;
    Ok(())
}

fn dp_defaults_response(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["defaults", "rev"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    dp_defaults(&obj["defaults"], &push(path, "defaults"))?;
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    Ok(())
}

pub fn validate_device_policy(value: &Value, name: &str) -> OpsResult<()> {
    let path = Vec::new();
    let res = match name {
        "Tiers" => dp_tiers(value, &path),
        "Kind" => check_str_enum(value, KIND_KEYS, &path),
        "NodeId" => dp_node_id(value, &path),
        "Ceiling" => dp_ceiling(value, &path),
        "Defaults" => dp_defaults(value, &path),
        "PolicyRecord" => dp_policy_record(value, &path),
        "DevicePermissions" => dp_device_permissions(value, &path),
        "PermissionsListing" => dp_permissions_listing(value, &path),
        "CeilingRequest" => dp_ceiling_request(value, &path),
        "ExecutionReconcile" => check_str_enum(value, EXEC_RECONCILE, &path),
        "CeilingResponse" => dp_ceiling_response(value, &path),
        "DefaultsRequest" => dp_defaults_request(value, &path),
        "DefaultsWriteResponse" => dp_defaults_write_response(value, &path),
        "DefaultsResponse" => dp_defaults_response(value, &path),
        _ => {
            return Err(OpsError::value_error(format!(
                "Unknown device policy schema: {name}"
            )))
        }
    };
    res.map_err(|e| e.format("device policy", name))
}

// ── 3. device_waits_v1.schema.json (device_waits) ───────────────────────────

const WAIT_STATES: &[&str] = &["pending", "delivered", "cancelled", "failed"];
const WAIT_DISPOSITIONS: &[&str] = &["started", "steered", "queued"];
const WAIT_CLOSE_REASONS: &[&str] = &[
    "owner_cancelled",
    "conversation_deleted",
    "conversation_missing",
    "start_failed",
];

fn dw_id(v: &Value, path: &[String]) -> SRes {
    check_str_bounds(v, Some(1), Some(256), path).map(|_| ())
}

fn dw_cursor(v: &Value, path: &[String]) -> SRes {
    check_str_bounds(v, Some(1), Some(289), path).map(|_| ())
}

fn dw_timestamp(v: &Value, path: &[String]) -> SRes {
    check_int_min(v, 0, path)
}

fn dw_device_key(v: &Value, path: &[String]) -> SRes {
    let s = check_str_bounds(v, None, None, path)?;
    if is_valid_hex_lower_len(s, 32) {
        Ok(())
    } else {
        Err(SchemaErr::new(
            path,
            format!("'{s}' does not match '^[0-9a-f]{{32}}$'"),
        ))
    }
}

fn dw_reason(v: &Value, path: &[String]) -> SRes {
    check_str_bounds(v, Some(1), Some(2000), path).map(|_| ())
}

fn dw_close_reason(v: &Value, path: &[String]) -> SRes {
    if v.is_null() {
        return Ok(());
    }
    check_str_enum(v, WAIT_CLOSE_REASONS, path)
}

fn dw_device(v: &Value, path: &[String], include_key: bool) -> SRes {
    let obj = as_obj(v, path)?;
    let keys: &[&str] = if include_key {
        &["selector", "agentId", "name", "key"]
    } else {
        &["selector", "agentId", "name"]
    };
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_str_bounds(
        &obj["selector"],
        Some(1),
        Some(256),
        &push(path, "selector"),
    )?;
    if !obj["agentId"].is_null() {
        dw_id(&obj["agentId"], &push(path, "agentId"))?;
    }
    if !obj["name"].is_null() {
        check_str_bounds(&obj["name"], None, Some(256), &push(path, "name"))?;
    }
    if include_key {
        dw_device_key(&obj["key"], &push(path, "key"))?;
    }
    Ok(())
}

fn dw_wake(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["toolsConfig", "overrides"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    as_obj(&obj["toolsConfig"], &push(path, "toolsConfig"))?;
    as_obj(&obj["overrides"], &push(path, "overrides"))?;
    Ok(())
}

fn dw_delivery(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &[
        "agentId",
        "connectionEpoch",
        "connectedAt",
        "commandId",
        "disposition",
        "deliveredAt",
    ];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    dw_id(&obj["agentId"], &push(path, "agentId"))?;
    check_int_min(&obj["connectionEpoch"], 1, &push(path, "connectionEpoch"))?;
    dw_timestamp(&obj["connectedAt"], &push(path, "connectedAt"))?;
    dw_id(&obj["commandId"], &push(path, "commandId"))?;
    check_str_enum(
        &obj["disposition"],
        WAIT_DISPOSITIONS,
        &push(path, "disposition"),
    )?;
    dw_timestamp(&obj["deliveredAt"], &push(path, "deliveredAt"))?;
    Ok(())
}

fn dw_wait(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &[
        "version",
        "owner",
        "waitId",
        "state",
        "conversationId",
        "device",
        "reason",
        "wake",
        "source",
        "createdAt",
        "delivery",
        "closedAt",
        "closeReason",
    ];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    check_int_min(&obj["owner"], 1, &push(path, "owner"))?;
    dw_id(&obj["waitId"], &push(path, "waitId"))?;
    check_str_enum(&obj["state"], WAIT_STATES, &push(path, "state"))?;
    dw_id(&obj["conversationId"], &push(path, "conversationId"))?;
    dw_device(&obj["device"], &push(path, "device"), true)?;
    dw_reason(&obj["reason"], &push(path, "reason"))?;
    dw_wake(&obj["wake"], &push(path, "wake"))?;
    let s_path = push(path, "source");
    let src = as_obj(&obj["source"], &s_path)?;
    check_required(src, &["taskId", "turnId"], &s_path)?;
    check_no_additional(src, &["taskId", "turnId"], &s_path)?;
    check_str_bounds(&src["taskId"], None, Some(256), &push(&s_path, "taskId"))?;
    if !src["turnId"].is_null() {
        dw_id(&src["turnId"], &push(&s_path, "turnId"))?;
    }
    dw_timestamp(&obj["createdAt"], &push(path, "createdAt"))?;
    if !obj["delivery"].is_null() {
        dw_delivery(&obj["delivery"], &push(path, "delivery"))?;
    }
    if !obj["closedAt"].is_null() {
        dw_timestamp(&obj["closedAt"], &push(path, "closedAt"))?;
    }
    dw_close_reason(&obj["closeReason"], &push(path, "closeReason"))?;
    Ok(())
}

fn dw_pending_pointer(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["version", "owner", "waitId", "conversationId", "deviceKey"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    check_int_min(&obj["owner"], 1, &push(path, "owner"))?;
    dw_id(&obj["waitId"], &push(path, "waitId"))?;
    dw_id(&obj["conversationId"], &push(path, "conversationId"))?;
    dw_device_key(&obj["deviceKey"], &push(path, "deviceKey"))?;
    Ok(())
}

fn dw_public_wait(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &[
        "waitId",
        "state",
        "conversationId",
        "device",
        "reason",
        "createdAt",
        "delivery",
        "closedAt",
        "closeReason",
    ];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    dw_id(&obj["waitId"], &push(path, "waitId"))?;
    check_str_enum(&obj["state"], WAIT_STATES, &push(path, "state"))?;
    dw_id(&obj["conversationId"], &push(path, "conversationId"))?;
    dw_device(&obj["device"], &push(path, "device"), false)?;
    dw_reason(&obj["reason"], &push(path, "reason"))?;
    dw_timestamp(&obj["createdAt"], &push(path, "createdAt"))?;
    if !obj["delivery"].is_null() {
        dw_delivery(&obj["delivery"], &push(path, "delivery"))?;
    }
    if !obj["closedAt"].is_null() {
        dw_timestamp(&obj["closedAt"], &push(path, "closedAt"))?;
    }
    dw_close_reason(&obj["closeReason"], &push(path, "closeReason"))?;
    Ok(())
}

fn dw_wait_page(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["waits", "nextCursor"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    let w_path = push(path, "waits");
    let waits = obj["waits"]
        .as_array()
        .ok_or_else(|| SchemaErr::new(&w_path, "value is not of type 'array'"))?;
    for (idx, item) in waits.iter().enumerate() {
        dw_public_wait(item, &push(&w_path, idx.to_string()))?;
    }
    if !obj["nextCursor"].is_null() {
        dw_cursor(&obj["nextCursor"], &push(path, "nextCursor"))?;
    }
    Ok(())
}

fn dw_wait_list_query(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_no_additional(obj, &["includeClosed", "cursor"], path)?;
    if let Some(ic) = obj.get("includeClosed") {
        check_str_enum(ic, &["true", "false"], &push(path, "includeClosed"))?;
    }
    if let Some(cur) = obj.get("cursor") {
        dw_cursor(cur, &push(path, "cursor"))?;
    }
    Ok(())
}

fn dw_await_args(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["device", "reason"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_str_bounds(&obj["device"], Some(1), Some(256), &push(path, "device"))?;
    check_str_bounds(&obj["reason"], Some(1), Some(2000), &push(path, "reason"))?;
    Ok(())
}

pub fn validate_device_wait(value: &Value, name: &str) -> OpsResult<()> {
    let path = Vec::new();
    let res = match name {
        "id" => dw_id(value, &path),
        "cursor" => dw_cursor(value, &path),
        "timestamp" => dw_timestamp(value, &path),
        "deviceKey" => dw_device_key(value, &path),
        "reason" => dw_reason(value, &path),
        "device" => dw_device(value, &path, true),
        "wake" => dw_wake(value, &path),
        "delivery" => dw_delivery(value, &path),
        "closeReason" => dw_close_reason(value, &path),
        "wait" => dw_wait(value, &path),
        "pendingPointer" => dw_pending_pointer(value, &path),
        "publicWait" => dw_public_wait(value, &path),
        "waitPage" => dw_wait_page(value, &path),
        "waitListQuery" => dw_wait_list_query(value, &path),
        "awaitDeviceArguments" => dw_await_args(value, &path),
        _ => {
            return Err(OpsError::value_error(format!(
                "Unknown device wait schema: {name}"
            )))
        }
    };
    res.map_err(|e| e.format("device wait", name))
}

// ── 4. desktop_node_registry_v1.schema.json (node_registry) ─────────────────

const NODE_KINDS: &[&str] = &["computer", "server"];
const CONFLICT_REASONS: &[&str] = &["credential_reused", "node_id_taken", "duplicate_boot"];

fn nr_id(v: &Value, path: &[String]) -> SRes {
    let s = check_str_bounds(v, None, None, path)?;
    if is_valid_node_id_str(s) {
        Ok(())
    } else {
        Err(SchemaErr::new(
            path,
            format!("'{s}' does not match '^[A-Za-z0-9_.-]{{1,128}}$'"),
        ))
    }
}

fn nr_owner(v: &Value, path: &[String]) -> SRes {
    check_int_min(v, 1, path)
}

fn nr_timestamp(v: &Value, path: &[String]) -> SRes {
    check_num_min(v, 0.0, path)
}

fn nr_fingerprint(v: &Value, path: &[String]) -> SRes {
    let s = check_str_bounds(v, None, None, path)?;
    if is_valid_fingerprint_str(s) {
        Ok(())
    } else {
        Err(SchemaErr::new(
            path,
            format!("'{s}' does not match '^[0-9A-F]{{4}}-[0-9A-F]{{4}}$'"),
        ))
    }
}

fn nr_pending_credential(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &[
        "credentialId",
        "fingerprint",
        "pairedAt",
        "name",
        "platform",
        "kind",
    ];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_str_bounds(
        &obj["credentialId"],
        Some(1),
        Some(128),
        &push(path, "credentialId"),
    )?;
    nr_fingerprint(&obj["fingerprint"], &push(path, "fingerprint"))?;
    nr_timestamp(&obj["pairedAt"], &push(path, "pairedAt"))?;
    check_str_bounds(&obj["name"], None, Some(80), &push(path, "name"))?;
    check_str_bounds(&obj["platform"], None, Some(40), &push(path, "platform"))?;
    check_str_enum(&obj["kind"], NODE_KINDS, &push(path, "kind"))?;
    Ok(())
}

fn nr_conflict(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["reason", "agentId", "at"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_str_enum(&obj["reason"], CONFLICT_REASONS, &push(path, "reason"))?;
    check_str_bounds(&obj["agentId"], None, Some(256), &push(path, "agentId"))?;
    nr_timestamp(&obj["at"], &push(path, "at"))?;
    Ok(())
}

fn nr_node_record(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let req = &[
        "version",
        "owner",
        "nodeId",
        "state",
        "credentialId",
        "fingerprint",
        "name",
        "platform",
        "kind",
        "origin",
        "pairedAt",
        "confirmedAt",
        "replacement",
        "conflict",
        "predecessor",
    ];
    let allowed = &[
        "version",
        "owner",
        "nodeId",
        "state",
        "credentialId",
        "fingerprint",
        "name",
        "platform",
        "kind",
        "origin",
        "pairedAt",
        "confirmedAt",
        "replacement",
        "conflict",
        "predecessorCredentialId",
        "predecessor",
    ];
    check_required(obj, req, path)?;
    check_no_additional(obj, allowed, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    nr_owner(&obj["owner"], &push(path, "owner"))?;
    nr_id(&obj["nodeId"], &push(path, "nodeId"))?;
    check_str_enum(&obj["state"], &["pending", "active"], &push(path, "state"))?;
    check_str_bounds(
        &obj["credentialId"],
        Some(1),
        Some(128),
        &push(path, "credentialId"),
    )?;
    nr_fingerprint(&obj["fingerprint"], &push(path, "fingerprint"))?;
    check_str_bounds(&obj["name"], None, Some(80), &push(path, "name"))?;
    check_str_bounds(&obj["platform"], None, Some(40), &push(path, "platform"))?;
    check_str_enum(&obj["kind"], NODE_KINDS, &push(path, "kind"))?;
    check_str_enum(
        &obj["origin"],
        &["pairing", "adopted"],
        &push(path, "origin"),
    )?;
    nr_timestamp(&obj["pairedAt"], &push(path, "pairedAt"))?;
    if !obj["confirmedAt"].is_null() {
        nr_timestamp(&obj["confirmedAt"], &push(path, "confirmedAt"))?;
    }
    if !obj["replacement"].is_null() {
        nr_pending_credential(&obj["replacement"], &push(path, "replacement"))?;
    }
    if !obj["conflict"].is_null() {
        nr_conflict(&obj["conflict"], &push(path, "conflict"))?;
    }
    if let Some(pc) = obj.get("predecessorCredentialId") {
        check_str_bounds(
            pc,
            Some(1),
            Some(256),
            &push(path, "predecessorCredentialId"),
        )?;
    }
    if !obj["predecessor"].is_null() {
        nr_id(&obj["predecessor"], &push(path, "predecessor"))?;
    }
    Ok(())
}

fn nr_credential_index(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["version", "owner", "credentialId", "nodeId"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    nr_owner(&obj["owner"], &push(path, "owner"))?;
    check_str_bounds(
        &obj["credentialId"],
        Some(1),
        Some(128),
        &push(path, "credentialId"),
    )?;
    nr_id(&obj["nodeId"], &push(path, "nodeId"))?;
    Ok(())
}

fn nr_pairing_record(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &[
        "version",
        "owner",
        "accountUserId",
        "tenantId",
        "pairingId",
        "expiresAt",
        "state",
        "codeDigest",
        "linkDigest",
        "redeemedBy",
    ];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    nr_owner(&obj["owner"], &push(path, "owner"))?;
    check_str_bounds(
        &obj["accountUserId"],
        None,
        Some(256),
        &push(path, "accountUserId"),
    )?;
    if !obj["tenantId"].is_null() {
        check_str_bounds(&obj["tenantId"], None, Some(256), &push(path, "tenantId"))?;
    }
    let pid_path = push(path, "pairingId");
    let pid = check_str_bounds(&obj["pairingId"], None, None, &pid_path)?;
    if !is_valid_pairing_id(pid) {
        return Err(SchemaErr::new(
            &pid_path,
            format!("'{pid}' does not match '^pr-[0-9a-f]{{32}}$'"),
        ));
    }
    nr_timestamp(&obj["expiresAt"], &push(path, "expiresAt"))?;
    check_str_enum(&obj["state"], &["open", "redeemed"], &push(path, "state"))?;
    for field in ["codeDigest", "linkDigest"] {
        let fpath = push(path, field);
        let digest = check_str_bounds(&obj[field], None, None, &fpath)?;
        if !is_valid_hex_lower_len(digest, 64) {
            return Err(SchemaErr::new(
                &fpath,
                format!("'{digest}' does not match '^[0-9a-f]{{64}}$'"),
            ));
        }
    }
    if !obj["redeemedBy"].is_null() {
        nr_id(&obj["redeemedBy"], &push(path, "redeemedBy"))?;
    }
    Ok(())
}

fn nr_pairing_index(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    let keys = &["version", "pairingKey"];
    check_required(obj, keys, path)?;
    check_no_additional(obj, keys, path)?;
    check_const_i64(&obj["version"], 1, &push(path, "version"))?;
    let pk_path = push(path, "pairingKey");
    let pk = check_str_bounds(&obj["pairingKey"], None, None, &pk_path)?;
    if !is_valid_pairing_key(pk) {
        return Err(SchemaErr::new(
            &pk_path,
            format!("'{pk}' does not match '^[0-9]+:pr-[0-9a-f]{{32}}$'"),
        ));
    }
    Ok(())
}

fn nr_confirm_request(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_no_additional(obj, &["name"], path)?;
    if let Some(n) = obj.get("name") {
        check_str_bounds(n, Some(1), Some(80), &push(path, "name"))?;
    }
    Ok(())
}

fn nr_rename_request(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["name"], path)?;
    check_no_additional(obj, &["name"], path)?;
    check_str_bounds(&obj["name"], Some(1), Some(80), &push(path, "name"))?;
    Ok(())
}

fn nr_node_transition(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["node_id", "state"], path)?;
    check_no_additional(
        obj,
        &["node_id", "state", "revoked_credentials", "disconnected"],
        path,
    )?;
    nr_id(&obj["node_id"], &push(path, "node_id"))?;
    check_str_enum(
        &obj["state"],
        &["active", "pending", "removed"],
        &push(path, "state"),
    )?;
    for field in ["revoked_credentials", "disconnected"] {
        if let Some(arr_v) = obj.get(field) {
            let fpath = push(path, field);
            let arr = arr_v
                .as_array()
                .ok_or_else(|| SchemaErr::new(&fpath, "value is not of type 'array'"))?;
            for (idx, item) in arr.iter().enumerate() {
                check_str_bounds(item, None, None, &push(&fpath, idx.to_string()))?;
            }
        }
    }
    Ok(())
}

fn nr_devices_changed(v: &Value, path: &[String]) -> SRes {
    let obj = as_obj(v, path)?;
    check_required(obj, &["userId", "rev"], path)?;
    check_no_additional(obj, &["userId", "rev"], path)?;
    check_str_bounds(&obj["userId"], None, None, &push(path, "userId"))?;
    check_int_min(&obj["rev"], 0, &push(path, "rev"))?;
    Ok(())
}

pub fn validate_node_registry(value: &Value, name: &str) -> OpsResult<()> {
    let path = Vec::new();
    let res = match name {
        "id" => nr_id(value, &path),
        "owner" => nr_owner(value, &path),
        "timestamp" => nr_timestamp(value, &path),
        "fingerprint" => nr_fingerprint(value, &path),
        "pendingCredential" => nr_pending_credential(value, &path),
        "conflict" => nr_conflict(value, &path),
        "nodeRecord" => nr_node_record(value, &path),
        "credentialIndex" => nr_credential_index(value, &path),
        "pairingRecord" => nr_pairing_record(value, &path),
        "pairingIndex" => nr_pairing_index(value, &path),
        "confirmRequest" => nr_confirm_request(value, &path),
        "renameRequest" => nr_rename_request(value, &path),
        "nodeTransition" => nr_node_transition(value, &path),
        "devicesChanged" => nr_devices_changed(value, &path),
        _ => {
            return Err(OpsError::value_error(format!(
                "Unknown node registry schema: {name}"
            )))
        }
    };
    res.map_err(|e| e.format("node registry", name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full_tiers() -> Value {
        json!({
            "read": true,
            "write": true,
            "exec": false,
            "gui": false,
            "egress": true,
            "codex_login": false,
        })
    }

    fn full_ceiling() -> Value {
        json!({
            "write": true,
            "exec": false,
            "gui": false,
            "egress": true,
            "codex_login": false,
        })
    }

    fn full_defaults() -> Value {
        json!({"computer": "node-1", "server": null, "browser": "br-1"})
    }

    #[test]
    fn system_facts_matrix_validates_os_shells_lengths_and_sentinels() {
        let valid = json!({
            "os": "linux",
            "release": "6.8.0",
            "version": "#1 SMP",
            "arch": "x86_64",
            "shells": {"available": ["sh", "powershell"], "default": "sh"},
        });
        assert!(is_valid_system_facts(&valid));
        assert!(is_valid_system_facts(&json!({
            "os": "windows",
            "shells": {"available": ["cmd", "powershell", "sh"], "default": "powershell"},
        })));
        assert!(is_valid_system_facts(&json!({
            "os": "macos",
            "shells": {"available": ["sh"], "default": "sh"},
        })));

        // Non-object, sentinel, unknown os, over-length strings, empty/dup/bad shells all fail.
        let invalid_cases = [
            json!("not-an-object"),
            json!({"__nonfinite__": true}),
            json!({"os": "freebsd", "shells": {"available": ["sh"], "default": "sh"}}),
            json!({"os": "linux", "release": "x".repeat(129), "shells": {"available": ["sh"], "default": "sh"}}),
            json!({"os": "linux", "arch": 64, "shells": {"available": ["sh"], "default": "sh"}}),
            json!({"os": "linux", "shells": {"available": [], "default": "sh"}}),
            json!({"os": "linux", "shells": {"available": ["sh", "sh"], "default": "sh"}}),
            json!({"os": "linux", "shells": {"available": ["bash"], "default": "sh"}}),
            json!({"os": "linux", "shells": {"available": ["sh"], "default": "zsh"}}),
        ];
        for bad in invalid_cases {
            assert!(!is_valid_system_facts(&bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn device_policy_schema_matrix_covers_all_definitions_and_negative_controls() {
        let perms = json!({
            "node_id": "node-1",
            "home": full_tiers(),
            "device": full_tiers(),
            "effective": full_tiers(),
            "rev": 3,
        });
        let positive = [
            ("Tiers", full_tiers()),
            ("Kind", json!("computer")),
            ("NodeId", json!("node-1")),
            ("Ceiling", full_ceiling()),
            ("Defaults", full_defaults()),
            (
                "PolicyRecord",
                json!({
                    "version": 1,
                    "owner": 7,
                    "ceilings": {"node-1": full_ceiling()},
                    "defaults": full_defaults(),
                    "last_ceiling_write": "node-1",
                }),
            ),
            ("DevicePermissions", perms.clone()),
            (
                "PermissionsListing",
                json!({"permissions": {"node-1": perms}, "rev": 3, "liveness_window_s": 15}),
            ),
            (
                "CeilingRequest",
                json!({"expected_revision": 0, "tiers": {"read": true, "write": false}}),
            ),
            ("ExecutionReconcile", json!("applied")),
            (
                "CeilingResponse",
                json!({
                    "node_id": "node-1",
                    "home": full_tiers(),
                    "device": null,
                    "effective": full_tiers(),
                    "rev": 4,
                    "execution": "not_split",
                }),
            ),
            (
                "DefaultsRequest",
                json!({"computer": null, "server": "srv-1"}),
            ),
            (
                "DefaultsWriteResponse",
                json!({"defaults": full_defaults(), "rev": 2, "execution": "applied"}),
            ),
            (
                "DefaultsResponse",
                json!({"defaults": full_defaults(), "rev": 2}),
            ),
        ];
        for (name, val) in positive {
            assert!(
                validate_device_policy(&val, name).is_ok(),
                "{name} should validate: {val}"
            );
        }

        let negative = [
            (
                "CeilingRequest",
                json!({"expected_revision": 0, "tiers": {"read": false}}),
                "(tiers.read): True was expected",
            ),
            (
                "CeilingRequest",
                json!({"expected_revision": -1, "tiers": {}}),
                "(expected_revision): -1 is less than the minimum of 0",
            ),
            (
                "PolicyRecord",
                json!({"version": 2, "owner": 1, "ceilings": {}, "defaults": full_defaults()}),
                "(version): 1 was expected",
            ),
            (
                "PolicyRecord",
                json!({"version": 1, "owner": 0, "ceilings": {}, "defaults": full_defaults()}),
                "(owner): 0 is less than the minimum of 1",
            ),
            (
                "PermissionsListing",
                json!({"permissions": {}, "rev": 0, "liveness_window_s": 30}),
                "(liveness_window_s): 15 was expected",
            ),
            (
                "DefaultsRequest",
                json!({"unknown_kind": "x"}),
                "Additional properties are not allowed ('unknown_kind' was unexpected)",
            ),
            ("Kind", json!("tablet"), "'tablet' is not one of"),
            (
                "ExecutionReconcile",
                json!("ignored"),
                "'ignored' is not one of",
            ),
            ("NodeId", json!(""), "string is too short"),
            (
                "Tiers",
                json!({"__cycle__": true}),
                "value is not of type 'object'",
            ),
        ];
        for (name, val, expected_substr) in negative {
            let err = validate_device_policy(&val, name)
                .expect_err(&format!("{name} should reject {val}"));
            assert!(
                err.message.contains(expected_substr),
                "{name}: expected {expected_substr:?} in {:?}",
                err.message
            );
        }

        assert_eq!(
            validate_device_policy(&json!({}), "NoSuchSchema")
                .unwrap_err()
                .message,
            "Unknown device policy schema: NoSuchSchema"
        );
    }

    #[test]
    fn device_wait_schema_matrix_covers_all_definitions_and_negative_controls() {
        let dev_key = "0123456789abcdef0123456789abcdef";
        let delivery = json!({
            "agentId": "a1",
            "connectionEpoch": 1,
            "connectedAt": 1000,
            "commandId": "cmd-1",
            "disposition": "started",
            "deliveredAt": 1001,
        });
        let wait = json!({
            "version": 1,
            "owner": 1,
            "waitId": "dw-1",
            "state": "delivered",
            "conversationId": "conv-1",
            "device": {"selector": "mac", "agentId": "a1", "name": "Mac", "key": dev_key},
            "reason": "run tests",
            "wake": {"toolsConfig": {}, "overrides": {}},
            "source": {"taskId": "t1", "turnId": null},
            "createdAt": 900,
            "delivery": delivery,
            "closedAt": 1001,
            "closeReason": null,
        });
        let public_wait = json!({
            "waitId": "dw-1",
            "state": "cancelled",
            "conversationId": "conv-1",
            "device": {"selector": "mac", "agentId": null, "name": null},
            "reason": "run tests",
            "createdAt": 900,
            "delivery": null,
            "closedAt": 1001,
            "closeReason": "owner_cancelled",
        });

        let positive = [
            ("id", json!("abc")),
            ("cursor", json!("cur-1")),
            ("timestamp", json!(0)),
            ("deviceKey", json!(dev_key)),
            ("reason", json!("wait for build")),
            (
                "device",
                json!({"selector": "mac", "agentId": null, "name": null, "key": dev_key}),
            ),
            ("wake", json!({"toolsConfig": {}, "overrides": {}})),
            ("delivery", delivery),
            ("closeReason", Value::Null),
            ("closeReason", json!("conversation_missing")),
            ("wait", wait),
            (
                "pendingPointer",
                json!({"version": 1, "owner": 1, "waitId": "dw-1", "conversationId": "c1", "deviceKey": dev_key}),
            ),
            ("publicWait", public_wait.clone()),
            (
                "waitPage",
                json!({"waits": [public_wait], "nextCursor": "c1"}),
            ),
            (
                "waitListQuery",
                json!({"includeClosed": "true", "cursor": "c1"}),
            ),
            (
                "awaitDeviceArguments",
                json!({"device": "mac", "reason": "build"}),
            ),
        ];
        for (name, val) in positive {
            assert!(
                validate_device_wait(&val, name).is_ok(),
                "{name} should validate: {val}"
            );
        }

        let negative = [
            (
                "deviceKey",
                json!("0123456789ABCDEF0123456789ABCDEF"),
                "does not match",
            ),
            ("timestamp", json!(-1), "is less than the minimum of 0"),
            ("reason", json!("x".repeat(2001)), "string is too long"),
            ("closeReason", json!("timeout"), "'timeout' is not one of"),
            (
                "delivery",
                json!({"agentId": "a1", "connectionEpoch": 0, "connectedAt": 1, "commandId": "c", "disposition": "started", "deliveredAt": 2}),
                "(connectionEpoch): 0 is less than the minimum of 1",
            ),
            (
                "waitListQuery",
                json!({"includeClosed": true}),
                "value is not one of",
            ),
            (
                "awaitDeviceArguments",
                json!({"device": "mac"}),
                "'reason' is a required property",
            ),
        ];
        for (name, val, expected_substr) in negative {
            let err =
                validate_device_wait(&val, name).expect_err(&format!("{name} should reject {val}"));
            assert!(
                err.message.contains(expected_substr),
                "{name}: expected {expected_substr:?} in {:?}",
                err.message
            );
        }
        assert_eq!(
            validate_device_wait(&json!({}), "NoSuchWait")
                .unwrap_err()
                .message,
            "Unknown device wait schema: NoSuchWait"
        );
    }

    #[test]
    fn node_registry_schema_matrix_covers_all_definitions_and_negative_controls() {
        let digest64 = "0123456789abcdef".repeat(4);
        let pairing_id = "pr-0123456789abcdef0123456789abcdef";
        let pending_cred = json!({
            "credentialId": "cred-2",
            "fingerprint": "ABCD-1234",
            "pairedAt": 100.5,
            "name": "Laptop",
            "platform": "macos",
            "kind": "computer",
        });
        let conflict = json!({"reason": "node_id_taken", "agentId": "a9", "at": 101.0});
        let node_rec = json!({
            "version": 1,
            "owner": 5,
            "nodeId": "node_1.a-b",
            "state": "active",
            "credentialId": "cred-1",
            "fingerprint": "00FF-99AA",
            "name": "Dev Box",
            "platform": "linux",
            "kind": "server",
            "origin": "pairing",
            "pairedAt": 50.0,
            "confirmedAt": 60.0,
            "replacement": pending_cred,
            "conflict": conflict,
            "predecessorCredentialId": "cred-0",
            "predecessor": "node-0",
        });

        let positive = [
            ("id", json!("node_1.a-b")),
            ("owner", json!(1)),
            ("timestamp", json!(0.0)),
            ("fingerprint", json!("ABCD-0123")),
            ("pendingCredential", pending_cred),
            ("conflict", conflict),
            ("nodeRecord", node_rec),
            (
                "credentialIndex",
                json!({"version": 1, "owner": 5, "credentialId": "cred-1", "nodeId": "node-1"}),
            ),
            (
                "pairingRecord",
                json!({
                    "version": 1,
                    "owner": 5,
                    "accountUserId": "u5",
                    "tenantId": null,
                    "pairingId": pairing_id,
                    "expiresAt": 999.0,
                    "state": "open",
                    "codeDigest": digest64,
                    "linkDigest": digest64,
                    "redeemedBy": null,
                }),
            ),
            (
                "pairingIndex",
                json!({"version": 1, "pairingKey": format!("5:{pairing_id}")}),
            ),
            ("confirmRequest", json!({"name": "My Mac"})),
            ("confirmRequest", json!({})),
            ("renameRequest", json!({"name": "New Name"})),
            (
                "nodeTransition",
                json!({"node_id": "node-1", "state": "removed", "revoked_credentials": ["c1"], "disconnected": ["a1"]}),
            ),
            ("devicesChanged", json!({"userId": "5", "rev": 0})),
        ];
        for (name, val) in positive {
            assert!(
                validate_node_registry(&val, name).is_ok(),
                "{name} should validate: {val}"
            );
        }

        let negative = [
            ("id", json!("bad/slash"), "does not match"),
            ("fingerprint", json!("abcd-1234"), "does not match"),
            ("timestamp", json!(true), "value is not of type 'number'"),
            ("timestamp", json!(-0.5), "is less than the minimum of 0"),
            (
                "pairingIndex",
                json!({"version": 1, "pairingKey": "abc:pr-0123456789abcdef0123456789abcdef"}),
                "(pairingKey):",
            ),
            (
                "renameRequest",
                json!({"name": ""}),
                "(name): string is too short",
            ),
            (
                "renameRequest",
                json!({"name": "x".repeat(81)}),
                "(name): string is too long",
            ),
            (
                "nodeTransition",
                json!({"node_id": "node-1", "state": "active", "revoked_credentials": "not-array"}),
                "(revoked_credentials): value is not of type 'array'",
            ),
        ];
        for (name, val, expected_substr) in negative {
            let err = validate_node_registry(&val, name)
                .expect_err(&format!("{name} should reject {val}"));
            assert!(
                err.message.contains(expected_substr),
                "{name}: expected {expected_substr:?} in {:?}",
                err.message
            );
        }
        assert_eq!(
            validate_node_registry(&json!({}), "NoSuchRegistry")
                .unwrap_err()
                .message,
            "Unknown node registry schema: NoSuchRegistry"
        );
    }
}

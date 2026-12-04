//! Pure-Rust core for `lib/desktop/node_registry.py`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::desktop::schemas::{is_valid_node_id_str, validate_node_registry};
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_node_validate",
    "desktop_node_valid_id",
    "desktop_node_observe_boot",
    "desktop_node_checked_row",
    "desktop_node_policy_witness",
    "desktop_node_plan_pairing",
    "desktop_node_plan_confirm",
    "desktop_node_plan_reject",
    "desktop_node_plan_rename",
    "desktop_node_plan_forget",
    "desktop_node_plan_forget_credential",
    "desktop_node_plan_admit_poll",
    "desktop_node_plan_adopt",
    "desktop_node_plan_record_conflict",
];

fn clamp_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn compute_fingerprint(node_id: &str, credential_id: &str) -> String {
    let input = format!("tofu-node-fingerprint/v1\0{node_id}\0{credential_id}");
    let hex_upper = hex::encode(Sha256::digest(input.as_bytes())).to_uppercase();
    format!("{}-{}", &hex_upper[..4], &hex_upper[4..8])
}

fn build_witness(node_id: &str, row: Option<&Map<String, Value>>, active: bool) -> Value {
    match row {
        Some(r) => json!({
            "id": node_id,
            "version": r.get("version").cloned().unwrap_or(json!(0)),
            "credential": r.get("value").and_then(|v| v.get("credentialId")).cloned().unwrap_or(Value::Null),
            "active": active,
        }),
        None => json!({
            "id": node_id,
            "version": 0,
            "credential": Value::Null,
            "active": active,
        }),
    }
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_node_validate" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_node_registry(value, name)?;
            Ok(Value::Bool(true))
        }
        "desktop_node_valid_id" => {
            let ok = payload
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(is_valid_node_id_str);
            Ok(Value::Bool(ok))
        }
        "desktop_node_observe_boot" => observe_boot(payload),
        "desktop_node_checked_row" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner must be an integer"))?;
            let definition = payload
                .get("definition")
                .and_then(Value::as_str)
                .unwrap_or("");
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("Invalid node registry record"))?;
            let val = row
                .get("value")
                .ok_or_else(|| OpsError::value_error("missing value"))?;
            validate_node_registry(val, definition)?;
            let rec_owner = val.get("owner").and_then(Value::as_i64);
            let version = row.get("version").and_then(Value::as_i64);
            if rec_owner != Some(owner) || version.is_none_or(|v| v < 1) {
                return Err(OpsError::value_error(
                    "node registry record escaped its owner",
                ));
            }
            Ok(Value::Bool(true))
        }
        "desktop_node_policy_witness" => {
            let node_id = payload.get("node_id").and_then(Value::as_str).unwrap_or("");
            let row = payload.get("row").and_then(Value::as_object);
            let active = payload
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(build_witness(node_id, row, active))
        }
        "desktop_node_plan_pairing" => plan_pairing(payload),
        "desktop_node_plan_confirm" => plan_confirm(payload),
        "desktop_node_plan_reject" => plan_reject(payload),
        "desktop_node_plan_rename" => plan_rename(payload),
        "desktop_node_plan_forget" => plan_forget(payload),
        "desktop_node_plan_forget_credential" => plan_forget_credential(payload),
        "desktop_node_plan_admit_poll" => plan_admit_poll(payload),
        "desktop_node_plan_adopt" => plan_adopt(payload),
        "desktop_node_plan_record_conflict" => plan_record_conflict(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown node_registry op: {op}"
        ))),
    }
}

fn observe_boot(payload: &Value) -> OpsResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let window = payload
        .get("window")
        .and_then(Value::as_f64)
        .unwrap_or(15.0);
    let boot_id = payload.get("boot_id").and_then(Value::as_str).unwrap_or("");
    let frame = payload
        .get("frame")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pres = payload
        .get("presence")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut cur_boot = pres
        .get("boot_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let prev_seen = pres.get("seen").and_then(Value::as_f64).unwrap_or(0.0);
    let prev_rtt = pres.get("rtt_ms").and_then(Value::as_i64);
    let mut superseded = Map::new();
    if let Some(sup_obj) = pres.get("superseded").and_then(Value::as_object) {
        for (b, s) in sup_obj {
            if let Some(ts) = s.as_f64() {
                if now - ts < window {
                    superseded.insert(b.clone(), json!(ts));
                }
            }
        }
    }

    let mut outcome = "same";
    if !boot_id.is_empty() {
        if superseded.contains_key(boot_id) {
            superseded.insert(boot_id.to_string(), json!(now));
            let mut next_pres = pres;
            next_pres.insert("superseded".into(), Value::Object(superseded));
            return Ok(json!({
                "outcome": "superseded",
                "presence": Value::Object(next_pres),
            }));
        }
        if !cur_boot.is_empty() && cur_boot != boot_id {
            superseded.insert(cur_boot.clone(), json!(prev_seen));
            outcome = "restarted";
        }
        cur_boot = boot_id.to_string();
    }

    let route = match frame.get("route").and_then(Value::as_str) {
        Some("direct") => Value::String("direct".into()),
        Some("browser_relay") => Value::String("browser_relay".into()),
        _ => Value::Null,
    };
    let rtt_ms = match frame.get("rtt_ms").and_then(Value::as_i64) {
        Some(v) if (0..3_600_000).contains(&v) => Value::Number(v.into()),
        _ => match prev_rtt {
            Some(v) => Value::Number(v.into()),
            None => Value::Null,
        },
    };
    let running = frame
        .get("active_command_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    Ok(json!({
        "outcome": outcome,
        "presence": {
            "boot_id": cur_boot,
            "superseded": Value::Object(superseded),
            "route": route,
            "rtt_ms": rtt_ms,
            "running": running,
            "seen": now,
        }
    }))
}

fn plan_pairing(payload: &Value) -> OpsResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpsError::value_error("owner must be integer"))?;
    let node_id = payload.get("node_id").and_then(Value::as_str).unwrap_or("");
    let credential_id = payload
        .get("credential_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let previous_node_id = payload
        .get("previous_node_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let existing_row = payload.get("row").and_then(Value::as_object);
    let predecessor = payload.get("predecessor").and_then(Value::as_object);

    let fp = compute_fingerprint(node_id, credential_id);
    let name_clamped = clamp_chars(name, 80);
    let platform_clamped = clamp_chars(platform, 40);
    let pending = json!({
        "credentialId": credential_id,
        "fingerprint": fp,
        "pairedAt": now,
        "name": name_clamped,
        "platform": platform_clamped,
        "kind": kind,
    });

    let mut superseded: Vec<String> = Vec::new();
    let value = if let Some(row) = existing_row {
        let cur = row
            .get("value")
            .and_then(Value::as_object)
            .ok_or_else(|| OpsError::value_error("invalid existing row"))?;
        if cur.get("state").and_then(Value::as_str) == Some("active") {
            let mut next = cur.clone();
            if let Some(prev_rep) = next.get("replacement").and_then(Value::as_object) {
                if let Some(cid) = prev_rep.get("credentialId").and_then(Value::as_str) {
                    if cid != credential_id {
                        superseded.push(cid.to_string());
                    }
                }
            }
            next.insert("replacement".into(), pending);
            Value::Object(next)
        } else {
            if let Some(cid) = cur.get("credentialId").and_then(Value::as_str) {
                if cid != credential_id {
                    superseded.push(cid.to_string());
                }
            }
            let mut obj = Map::new();
            obj.insert("version".into(), json!(1));
            obj.insert("owner".into(), json!(owner));
            obj.insert("nodeId".into(), json!(node_id));
            obj.insert("state".into(), json!("pending"));
            obj.insert("credentialId".into(), json!(credential_id));
            obj.insert("fingerprint".into(), json!(fp));
            obj.insert("name".into(), json!(name_clamped));
            obj.insert("platform".into(), json!(platform_clamped));
            obj.insert("kind".into(), json!(kind));
            obj.insert("origin".into(), json!("pairing"));
            obj.insert("pairedAt".into(), json!(now));
            obj.insert("confirmedAt".into(), Value::Null);
            obj.insert("replacement".into(), Value::Null);
            obj.insert("conflict".into(), Value::Null);
            if let Some(pred) = predecessor {
                obj.insert("predecessor".into(), json!(previous_node_id));
                if let Some(pcid) = pred.get("credentialId") {
                    obj.insert("predecessorCredentialId".into(), pcid.clone());
                }
            } else {
                obj.insert("predecessor".into(), Value::Null);
            }
            Value::Object(obj)
        }
    } else {
        let mut obj = Map::new();
        obj.insert("version".into(), json!(1));
        obj.insert("owner".into(), json!(owner));
        obj.insert("nodeId".into(), json!(node_id));
        obj.insert("state".into(), json!("pending"));
        obj.insert("credentialId".into(), json!(credential_id));
        obj.insert("fingerprint".into(), json!(fp));
        obj.insert("name".into(), json!(name_clamped));
        obj.insert("platform".into(), json!(platform_clamped));
        obj.insert("kind".into(), json!(kind));
        obj.insert("origin".into(), json!("pairing"));
        obj.insert("pairedAt".into(), json!(now));
        obj.insert("confirmedAt".into(), Value::Null);
        obj.insert("replacement".into(), Value::Null);
        obj.insert("conflict".into(), Value::Null);
        if let Some(pred) = predecessor {
            obj.insert("predecessor".into(), json!(previous_node_id));
            if let Some(pcid) = pred.get("credentialId") {
                obj.insert("predecessorCredentialId".into(), pcid.clone());
            }
        } else {
            obj.insert("predecessor".into(), Value::Null);
        }
        Value::Object(obj)
    };

    validate_node_registry(&value, "nodeRecord")?;
    let witness = if let Some(row) = existing_row {
        let was_active = row
            .get("value")
            .and_then(|v| v.get("state"))
            .and_then(Value::as_str)
            == Some("active");
        let mut w = build_witness(node_id, Some(row), was_active);
        if let Some(wobj) = w.as_object_mut() {
            wobj.insert("next".into(), value.clone());
        }
        w
    } else {
        Value::Null
    };
    Ok(json!({
        "value": value,
        "superseded": superseded,
        "witness": witness,
    }))
}

fn plan_confirm(payload: &Value) -> OpsResult<Value> {
    let mut val = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| OpsError::value_error("value must be an object"))?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);

    let mut revoked: Vec<String> = Vec::new();
    let mut predecessors: Vec<Value> = Vec::new();

    if let Some(pred) = val
        .get("predecessor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
    {
        let pcid = val.remove("predecessorCredentialId").unwrap_or(Value::Null);
        predecessors.push(json!([pred, pcid]));
        val.insert("predecessor".into(), Value::Null);
    }

    let state = val
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if state == "pending" {
        val.insert("state".into(), json!("active"));
        val.insert("confirmedAt".into(), json!(now));
    } else if let Some(new_rep) = val.get("replacement").and_then(Value::as_object).cloned() {
        if let Some(old_cid) = val.get("credentialId").and_then(Value::as_str) {
            revoked.push(old_cid.to_string());
        }
        val.insert(
            "credentialId".into(),
            new_rep.get("credentialId").cloned().unwrap_or(Value::Null),
        );
        val.insert(
            "fingerprint".into(),
            new_rep.get("fingerprint").cloned().unwrap_or(Value::Null),
        );
        val.insert(
            "platform".into(),
            new_rep.get("platform").cloned().unwrap_or(Value::Null),
        );
        val.insert(
            "kind".into(),
            new_rep.get("kind").cloned().unwrap_or(Value::Null),
        );
        val.insert(
            "pairedAt".into(),
            new_rep.get("pairedAt").cloned().unwrap_or(Value::Null),
        );
        val.insert("confirmedAt".into(), json!(now));
        val.insert("origin".into(), json!("pairing"));
        val.insert("replacement".into(), Value::Null);
        let rep_name = new_rep.get("name").and_then(Value::as_str).unwrap_or("");
        if !rep_name.is_empty() {
            val.insert("name".into(), json!(rep_name));
        }
    } else if val.get("conflict").is_none_or(Value::is_null) && name.is_none() {
        return Err(OpsError::new(
            "NodeStateError",
            "This node is already confirmed.",
        ));
    }

    val.insert("conflict".into(), Value::Null);
    if let Some(n) = name {
        val.insert("name".into(), json!(clamp_chars(n, 80)));
    }
    let next = Value::Object(val);
    validate_node_registry(&next, "nodeRecord")?;
    Ok(json!({
        "value": next,
        "revoked": revoked,
        "predecessors": predecessors,
    }))
}

fn plan_reject(payload: &Value) -> OpsResult<Value> {
    let mut val = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| OpsError::value_error("value must be an object"))?;
    let Some(rep) = val.get("replacement").and_then(Value::as_object) else {
        return Err(OpsError::new(
            "NodeStateError",
            "This node has no pairing waiting for confirmation.",
        ));
    };
    let cid = rep
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    val.insert("replacement".into(), Value::Null);
    let next = Value::Object(val);
    validate_node_registry(&next, "nodeRecord")?;
    Ok(json!({
        "value": next,
        "revoked": [cid],
    }))
}

fn plan_rename(payload: &Value) -> OpsResult<Value> {
    let mut val = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| OpsError::value_error("value must be an object"))?;
    let name = clamp_chars(
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        80,
    );
    if val.get("name").and_then(Value::as_str) == Some(name.as_str()) {
        return Ok(json!({ "changed": false, "value": Value::Object(val) }));
    }
    val.insert("name".into(), json!(name));
    let next = Value::Object(val);
    validate_node_registry(&next, "nodeRecord")?;
    Ok(json!({ "changed": true, "value": next }))
}

fn plan_forget(payload: &Value) -> OpsResult<Value> {
    let node_id = payload.get("node_id").and_then(Value::as_str).unwrap_or("");
    let Some(row) = payload.get("row").and_then(Value::as_object) else {
        return Err(OpsError::new("NodeNotFound", node_id));
    };
    let val = row
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::new("NodeNotFound", node_id))?;
    let expected_cred = payload.get("expected_credential").and_then(Value::as_str);
    let main_cred = val
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(exp) = expected_cred {
        if main_cred != exp {
            return Err(OpsError::new("NodeNotFound", node_id));
        }
    }
    let mut credentials = vec![main_cred.to_string()];
    if let Some(rep_cid) = val
        .get("replacement")
        .and_then(Value::as_object)
        .and_then(|r| r.get("credentialId"))
        .and_then(Value::as_str)
    {
        credentials.push(rep_cid.to_string());
    }
    let mut witness = build_witness(node_id, Some(row), false);
    if let Some(wobj) = witness.as_object_mut() {
        wobj.insert("next".into(), Value::Null);
    }
    let transfer_to = payload.get("transfer_to").and_then(Value::as_array);
    let target_record = payload.get("target_record").and_then(Value::as_object);
    if let Some(tt) = transfer_to {
        let expected_target_cred = tt.get(1).and_then(Value::as_str).unwrap_or("");
        let actual_target_cred = target_record
            .and_then(|r| r.get("credentialId"))
            .and_then(Value::as_str);
        if target_record.is_none() || actual_target_cred != Some(expected_target_cred) {
            return Err(OpsError::new(
                "NodeStateError",
                "Replacement changed. Refresh the device list.",
            ));
        }
    }
    Ok(json!({
        "credentials": credentials,
        "witness": witness,
    }))
}

fn plan_forget_credential(payload: &Value) -> OpsResult<Value> {
    let credential_id = payload
        .get("credential_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(record) = payload.get("record").and_then(Value::as_object) else {
        return Ok(json!({ "action": "unbind_only" }));
    };
    if record.get("credentialId").and_then(Value::as_str) == Some(credential_id) {
        return Ok(json!({ "action": "forget" }));
    }
    if record
        .get("replacement")
        .and_then(Value::as_object)
        .and_then(|r| r.get("credentialId"))
        .and_then(Value::as_str)
        == Some(credential_id)
    {
        return Ok(json!({ "action": "reject" }));
    }
    Ok(json!({ "action": "unbind_only" }))
}

fn pending_poll_credential<'a>(
    node: &'a Map<String, Value>,
    credential_id: &str,
) -> Option<&'a Map<String, Value>> {
    if node.get("credentialId").and_then(Value::as_str) == Some(credential_id) {
        (node.get("state").and_then(Value::as_str) == Some("pending")).then_some(node)
    } else {
        node.get("replacement").and_then(Value::as_object)
            .filter(|binding| binding.get("credentialId").and_then(Value::as_str) == Some(credential_id))
    }
}

/// Project the fingerprint of the presented credential's pending binding.
pub fn pending_poll_fingerprint<'a>(
    node: &'a Map<String, Value>,
    credential_id: &str,
) -> Option<&'a str> {
    pending_poll_credential(node, credential_id)?
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|fingerprint| super::schemas::is_valid_fingerprint_str(fingerprint))
}

fn plan_admit_poll(payload: &Value) -> OpsResult<Value> {
    let credential_id = payload
        .get("credential_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_node_id_str(agent_id) {
        return Ok(json!({
            "action": "return",
            "admission": {
                "state": "conflict",
                "node_id": clamp_chars(agent_id, 128),
                "fingerprint": Value::Null,
                "reason": "invalid_node_id",
                "restarted": false,
                "kind": Value::Null,
            }
        }));
    }
    let value = payload.get("node_value").and_then(Value::as_object);
    if let Some(val) = value {
        if let Some(pending) = pending_poll_credential(val, credential_id) {
            return Ok(json!({
                "action": "return",
                "admission": {
                    "state": "pending",
                    "node_id": agent_id,
                    "fingerprint": pending.get("fingerprint").cloned().unwrap_or(Value::Null),
                    "reason": "",
                    "restarted": false,
                    "kind": Value::Null,
                }
            }));
        }
        if val.get("credentialId").and_then(Value::as_str) == Some(credential_id) {
            return Ok(json!({
                "action": "observe_boot",
                "fingerprint": val.get("fingerprint").cloned().unwrap_or(Value::Null),
                "kind": val.get("kind").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    if let Some(bound) = payload.get("bound_value").and_then(Value::as_object) {
        let b_main = bound.get("credentialId").and_then(Value::as_str);
        let b_rep = bound
            .get("replacement")
            .and_then(Value::as_object)
            .and_then(|r| r.get("credentialId"))
            .and_then(Value::as_str);
        if b_main == Some(credential_id) || b_rep == Some(credential_id) {
            return Ok(json!({
                "action": "conflict",
                "conflict_node_id": bound.get("nodeId").cloned().unwrap_or(Value::Null),
                "reason": "credential_reused",
                "conflict_agent_id": agent_id,
                "admission": {
                    "state": "conflict",
                    "node_id": agent_id,
                    "fingerprint": Value::Null,
                    "reason": "credential_reused",
                    "restarted": false,
                    "kind": Value::Null,
                }
            }));
        }
    }
    if value.is_some() {
        return Ok(json!({
            "action": "conflict",
            "conflict_node_id": agent_id,
            "reason": "node_id_taken",
            "conflict_agent_id": agent_id,
            "admission": {
                "state": "conflict",
                "node_id": agent_id,
                "fingerprint": Value::Null,
                "reason": "node_id_taken",
                "restarted": false,
                "kind": Value::Null,
            }
        }));
    }
    Ok(json!({ "action": "adopt" }))
}

fn plan_adopt(payload: &Value) -> OpsResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpsError::value_error("owner must be integer"))?;
    let credential_id = payload
        .get("credential_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let agent_id = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let credential_origin = payload
        .get("credential_origin")
        .and_then(Value::as_str)
        .unwrap_or("desktop_pairing");
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let frame = payload
        .get("frame")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(key) = payload.get("key").and_then(Value::as_object) else {
        return Ok(json!({
            "action": "return",
            "admission": {
                "state": "revoked",
                "node_id": agent_id,
                "fingerprint": Value::Null,
                "reason": "credential_revoked",
                "restarted": false,
                "kind": Value::Null,
            }
        }));
    };
    let is_revoked = key
        .get("revoked_at")
        .is_some_and(|v| !v.is_null() && v != &json!(false) && v != &json!(0) && v != &json!(""));
    let is_disabled = key
        .get("disabled")
        .is_some_and(|v| !v.is_null() && v != &json!(false) && v != &json!(0) && v != &json!(""));
    if is_revoked || is_disabled {
        return Ok(json!({
            "action": "return",
            "admission": {
                "state": "revoked",
                "node_id": agent_id,
                "fingerprint": Value::Null,
                "reason": "credential_revoked",
                "restarted": false,
                "kind": Value::Null,
            }
        }));
    }
    if key
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("origin"))
        .and_then(Value::as_str)
        == Some(credential_origin)
    {
        return Ok(json!({
            "action": "return",
            "admission": {
                "state": "unregistered",
                "node_id": agent_id,
                "fingerprint": Value::Null,
                "reason": "node_unregistered",
                "restarted": false,
                "kind": Value::Null,
            }
        }));
    }
    let name_src = frame
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            key.get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(agent_id);
    let platform_src = frame.get("platform").and_then(Value::as_str).unwrap_or("");
    let kind = if frame.get("kind").and_then(Value::as_str) == Some("server") {
        "server"
    } else {
        "computer"
    };
    let paired_at = key
        .get("created_at")
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(now);
    let value = json!({
        "version": 1,
        "owner": owner,
        "nodeId": agent_id,
        "state": "active",
        "credentialId": credential_id,
        "fingerprint": compute_fingerprint(agent_id, credential_id),
        "name": clamp_chars(name_src, 80),
        "platform": clamp_chars(platform_src, 40),
        "kind": kind,
        "origin": "adopted",
        "pairedAt": paired_at,
        "confirmedAt": now,
        "replacement": Value::Null,
        "conflict": Value::Null,
        "predecessor": Value::Null,
    });
    validate_node_registry(&value, "nodeRecord")?;
    let mut witness = build_witness(agent_id, None, false);
    if let Some(wobj) = witness.as_object_mut() {
        wobj.insert("next".into(), value.clone());
    }
    Ok(json!({
        "action": "commit",
        "value": value,
        "witness": witness,
    }))
}

fn plan_record_conflict(payload: &Value) -> OpsResult<Value> {
    let mut val = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| OpsError::value_error("value must be an object"))?;
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let agent_id = clamp_chars(
        payload
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        256,
    );
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    if let Some(cur) = val.get("conflict").and_then(Value::as_object) {
        if cur.get("reason").and_then(Value::as_str) == Some(reason)
            && cur.get("agentId").and_then(Value::as_str) == Some(agent_id.as_str())
        {
            return Ok(json!({ "changed": false, "value": Value::Object(val) }));
        }
    }
    val.insert(
        "conflict".into(),
        json!({
            "reason": reason,
            "agentId": agent_id,
            "at": now,
        }),
    );
    let next = Value::Object(val);
    validate_node_registry(&next, "nodeRecord")?;
    Ok(json!({ "changed": true, "value": next }))
}

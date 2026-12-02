//! Bounded QGA framing and strict base64/status codecs (`rootless_vm/guest_agent.py`).

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{checked_regular_file, opt_f64, opt_i64, opt_str, req_str};

const MAX_RESPONSE_BYTES: usize = 24 * 1024 * 1024;

fn qga_err(msg: impl Into<String>) -> OpsError {
    OpsError::new("GuestAgentError", msg)
}

pub fn op_qga_build_frames(payload: &Value) -> OpsResult<Value> {
    let command = req_str(payload, "command")?;
    let request_id = req_str(payload, "request_id")?;
    let sync_value = opt_i64(payload, "sync_value")
        .ok_or_else(|| OpsError::value_error("missing integer 'sync_value'"))?;
    let sync_payload = json!({
        "execute": "guest-sync-delimited",
        "arguments": { "id": sync_value },
        "id": format!("sync-{request_id}"),
    });
    let mut cmd_obj = Map::new();
    cmd_obj.insert("execute".into(), Value::String(command.to_string()));
    cmd_obj.insert("id".into(), Value::String(request_id.to_string()));
    if let Some(args) = payload.get("arguments").filter(|v| !v.is_null()) {
        cmd_obj.insert("arguments".into(), args.clone());
    }
    let sync_json = serde_json::to_string(&sync_payload)
        .map_err(|e| OpsError::value_error(format!("failed to encode sync frame: {e}")))?;
    let cmd_json = serde_json::to_string(&Value::Object(cmd_obj))
        .map_err(|e| OpsError::value_error(format!("failed to encode command frame: {e}")))?;
    Ok(json!({
        "sync_json": sync_json,
        "cmd_json": cmd_json,
    }))
}

pub fn op_qga_parse_response(payload: &Value) -> OpsResult<Value> {
    if let Some(raw_len) = opt_i64(payload, "raw_len") {
        if raw_len as usize > MAX_RESPONSE_BYTES {
            return Err(qga_err("guest-agent response exceeds safety limit"));
        }
        if raw_len == 0 {
            return Err(qga_err("guest-agent channel closed"));
        }
    }
    let raw_b64 = req_str(payload, "raw_b64")?;
    let raw = B64
        .decode(raw_b64)
        .map_err(|_| qga_err("guest-agent returned invalid JSON"))?;
    if raw.len() > MAX_RESPONSE_BYTES {
        return Err(qga_err("guest-agent response exceeds safety limit"));
    }
    if raw.is_empty() {
        return Err(qga_err("guest-agent channel closed"));
    }
    let start = raw.iter().position(|&b| b != 0xff).unwrap_or(raw.len());
    let trimmed = &raw[start..];
    let text =
        std::str::from_utf8(trimmed).map_err(|_| qga_err("guest-agent returned invalid JSON"))?;
    let value: Value =
        serde_json::from_str(text).map_err(|_| qga_err("guest-agent returned invalid JSON"))?;
    if !value.is_object() {
        return Err(qga_err("guest-agent returned a non-object response"));
    }
    Ok(value)
}

pub fn op_qga_exec_arguments(payload: &Value) -> OpsResult<Value> {
    let command = req_str(payload, "command")?;
    let mut args = Map::new();
    args.insert("path".into(), json!("/bin/sh"));
    args.insert("arg".into(), json!(["-lc", command]));
    args.insert("capture-output".into(), json!(true));
    if let Some(env_obj) = payload.get("env").and_then(Value::as_object) {
        if !env_obj.is_empty() {
            let env_list: Vec<Value> = env_obj
                .iter()
                .map(|(k, v)| {
                    let vs = v.as_str().unwrap_or("");
                    Value::String(format!("{k}={vs}"))
                })
                .collect();
            args.insert("env".into(), Value::Array(env_list));
        }
    }
    Ok(Value::Object(args))
}

pub fn op_qga_decode_exec_status(payload: &Value) -> OpsResult<Value> {
    let status = payload
        .get("status")
        .ok_or_else(|| qga_err("invalid guest-exec-status response: None"))?;
    let Some(obj) = status.as_object() else {
        return Err(qga_err(format!(
            "invalid guest-exec-status response: {status}"
        )));
    };
    let exited = match obj.get("exited") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    };
    if !exited {
        return Ok(json!({ "exited": false }));
    }
    let out_b64 = match obj.get("out-data") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        _ => {
            return Err(qga_err(format!(
                "invalid completed exec response: {status}"
            )))
        }
    };
    let err_b64 = match obj.get("err-data") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        _ => {
            return Err(qga_err(format!(
                "invalid completed exec response: {status}"
            )))
        }
    };
    B64.decode(out_b64)
        .map_err(|_| qga_err(format!("invalid completed exec response: {status}")))?;
    B64.decode(err_b64)
        .map_err(|_| qga_err(format!("invalid completed exec response: {status}")))?;

    let return_code = if let Some(ec) = obj.get("exitcode") {
        ec.as_i64()
            .or_else(|| ec.as_str().and_then(|s| s.parse::<i64>().ok()))
            .ok_or_else(|| qga_err(format!("invalid completed exec response: {status}")))?
    } else if let Some(sig) = obj.get("signal") {
        let s = sig
            .as_i64()
            .or_else(|| sig.as_str().and_then(|v| v.parse::<i64>().ok()))
            .ok_or_else(|| qga_err(format!("invalid completed exec response: {status}")))?;
        128 + s
    } else {
        return Err(qga_err(format!(
            "invalid completed exec response: {status}"
        )));
    };

    let stdout_truncated = obj
        .get("out-truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stderr_truncated = obj
        .get("err-truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "exited": true,
        "stdout_b64": out_b64,
        "stderr_b64": err_b64,
        "return_code": return_code,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    }))
}

pub fn op_qga_validate_upload_start(payload: &Value) -> OpsResult<Value> {
    let source = req_str(payload, "source")?;
    let timeout = opt_f64(payload, "timeout")
        .ok_or_else(|| OpsError::value_error("upload timeout must be positive"))?;
    let home = opt_str(payload, "home");
    let resolved = checked_regular_file(source, home, "upload source")?;
    if !(timeout.is_finite() && timeout > 0.0) {
        return Err(OpsError::value_error("upload timeout must be positive"));
    }
    Ok(json!({ "source": resolved.to_string_lossy() }))
}

pub fn op_qga_decode_read_chunk(payload: &Value) -> OpsResult<Value> {
    let result = payload
        .get("result")
        .ok_or_else(|| qga_err("invalid guest file read: None"))?;
    let Some(obj) = result.as_object() else {
        return Err(qga_err(format!("invalid guest file read: {result}")));
    };
    let total = opt_i64(payload, "total").unwrap_or(0);
    let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(64 * 1024 * 1024);
    let buf_b64 = match obj.get("buf-b64") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return Err(qga_err("guest file read returned invalid base64")),
    };
    let decoded = B64
        .decode(buf_b64)
        .map_err(|_| qga_err("guest file read returned invalid base64"))?;
    let new_total = total + (decoded.len() as i64);
    if new_total > max_bytes {
        return Err(qga_err("guest file exceeds download safety limit"));
    }
    let eof = obj.get("eof").and_then(Value::as_bool).unwrap_or(false);
    Ok(json!({
        "chunk_b64": buf_b64,
        "new_total": new_total,
        "eof": eof,
    }))
}

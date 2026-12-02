#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/loopback_relay.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{
    opt_bool, opt_str, opt_str_vec, random_hex, req_i64, req_str, req_str_vec, write_file_atomic,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.loopback_relay.publish_record" => publish_record(payload),
        "runtime.loopback_relay.cleanup_record" => cleanup_record(payload),
        "runtime.loopback_relay.read_and_validate_endpoint" => read_and_validate_endpoint(payload),
        "runtime.loopback_relay.validate_request" => validate_request(payload),
        "runtime.loopback_relay.validate_response" => validate_response(payload),
        "runtime.loopback_relay.select_owner_role" => select_owner_role(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.loopback_relay op: {op}"
        ))),
    }
}

fn publish_record(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let format = req_str(payload, "format")?;
    let port = req_i64(payload, "port")?;
    let pid = req_i64(payload, "pid")?;
    let token = match opt_str(payload, "token").filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => random_hex(32)?,
    };
    let record = json!({
        "format": format,
        "host": "127.0.0.1",
        "port": port,
        "pid": pid,
        "token": token,
    });
    let bytes = serde_json::to_vec(&record)
        .map_err(|e| RpcError::value_error(format!("serialize relay record: {e}")))?;
    write_file_atomic(Path::new(path), &bytes, Some(0o600), ".relay-")?;
    Ok(json!({
        "host": "127.0.0.1",
        "port": port,
        "token": token,
    }))
}

fn cleanup_record(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let token = req_str(payload, "token")?;
    let removed = match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(val) => {
                if val
                    .get("token")
                    .and_then(Value::as_str)
                    .map(|t| t == token)
                    .unwrap_or(false)
                {
                    fs::remove_file(path).is_ok()
                } else {
                    false
                }
            }
            Err(_) => false,
        },
        Err(_) => false,
    };
    Ok(json!({ "removed": removed }))
}

fn read_and_validate_endpoint(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let expected_format = req_str(payload, "format")?;
    let name = req_str(payload, "name")?;
    let owner_label = opt_str(payload, "owner_label").unwrap_or("API process");

    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({
                "ok": false,
                "error": format!("The {name} owner ({owner_label}) has not published its relay"),
            }));
        }
        Err(_) => {
            return Ok(json!({
                "ok": false,
                "error": format!("The {name} relay record is unreadable"),
            }));
        }
    };

    let record: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            return Ok(json!({
                "ok": false,
                "error": format!("The {name} relay record is unreadable"),
            }));
        }
    };

    let valid = record.as_object().is_some_and(|obj| {
        let fmt_ok = obj.get("format").and_then(Value::as_str) == Some(expected_format);
        let host_ok = obj.get("host").and_then(Value::as_str) == Some("127.0.0.1");
        let port_ok = obj
            .get("port")
            .and_then(Value::as_i64)
            .map(|p| p > 0 && p < 65536)
            .unwrap_or(false);
        let token_ok = obj.get("token").and_then(Value::as_str).is_some();
        fmt_ok && host_ok && port_ok && token_ok
    });

    if !valid {
        return Ok(json!({
            "ok": false,
            "error": format!("The {name} relay record is invalid"),
        }));
    }

    Ok(json!({ "ok": true, "record": record }))
}

fn validate_request(payload: &Value) -> RpcResult<Value> {
    let expected_format = req_str(payload, "expected_format")?;
    let expected_token = req_str(payload, "expected_token")?;
    let methods = req_str_vec(payload, "methods")?;
    let session_methods = opt_str_vec(payload, "session_methods");

    let refused = || {
        json!({
            "accepted": false,
            "response": {
                "format": expected_format,
                "result": Value::Null,
                "error": "relay_refused",
            }
        })
    };

    // Support both raw `request` object and lightweight header envelope so large
    // params payloads do not need to be re-serialized across the RPC pipe.
    let (is_dict, fmt, token, method, params_is_dict, keep_req) =
        if let Some(req) = payload.get("request") {
            match req.as_object() {
                Some(obj) => (
                    true,
                    obj.get("format").and_then(Value::as_str),
                    obj.get("token").and_then(Value::as_str),
                    obj.get("method").and_then(Value::as_str),
                    obj.get("params").map(Value::is_object).unwrap_or(false),
                    obj.get("keep") == Some(&Value::Bool(true)),
                ),
                None => (false, None, None, None, false, false),
            }
        } else {
            (
                opt_bool(payload, "is_dict", false),
                opt_str(payload, "format"),
                opt_str(payload, "token"),
                opt_str(payload, "method"),
                opt_bool(payload, "params_is_dict", false),
                payload.get("keep") == Some(&Value::Bool(true)),
            )
        };

    let accepted = is_dict
        && fmt == Some(expected_format)
        && token
            .map(|t| constant_time_eq(t.as_bytes(), expected_token.as_bytes()))
            .unwrap_or(false)
        && method
            .map(|m| methods.iter().any(|allowed| allowed == m))
            .unwrap_or(false)
        && params_is_dict;

    if !accepted {
        return Ok(refused());
    }

    let method_name = method.unwrap_or("");
    let keep = keep_req && session_methods.iter().any(|m| m == method_name);
    Ok(json!({
        "accepted": true,
        "method": method_name,
        "keep": keep,
    }))
}

fn validate_response(payload: &Value) -> RpcResult<Value> {
    let expected_format = req_str(payload, "expected_format")?;
    let name = req_str(payload, "name")?;

    let (is_dict, fmt, error_val, kept) = if let Some(resp) = payload.get("response") {
        match resp.as_object() {
            Some(obj) => (
                true,
                obj.get("format").and_then(Value::as_str),
                obj.get("error"),
                obj.get("kept") == Some(&Value::Bool(true)),
            ),
            None => (false, None, None, false),
        }
    } else {
        (
            opt_bool(payload, "is_dict", false),
            opt_str(payload, "format"),
            payload.get("error"),
            payload.get("kept") == Some(&Value::Bool(true)),
        )
    };

    let error_is_none = matches!(error_val, None | Some(Value::Null));
    if !is_dict || fmt != Some(expected_format) || !error_is_none {
        let detail = if !is_dict {
            "malformed".to_string()
        } else {
            match error_val {
                None | Some(Value::Null) => "None".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            }
        };
        return Ok(json!({
            "ok": false,
            "error": format!("The {name} owner refused the relay call: {detail}"),
        }));
    }

    Ok(json!({ "ok": true, "kept": kept }))
}

fn select_owner_role(payload: &Value) -> RpcResult<Value> {
    let name = req_str(payload, "name")?;
    let process_role = req_str(payload, "process_role")?;
    let owner_role = opt_str(payload, "owner_role").unwrap_or("api");
    let relay_roles = opt_str_vec(payload, "relay_roles");
    let project = opt_str(payload, "project").unwrap_or("").trim();

    if process_role == owner_role {
        if project.is_empty() {
            return Err(RpcError::runtime_error(format!(
                "The {name} owner ({process_role}) needs its explicit project to publish its relay"
            )));
        }
        return Ok(json!({ "role": "owner", "project": project }));
    }
    if relay_roles.iter().any(|r| r == process_role) {
        if project.is_empty() {
            return Err(RpcError::runtime_error(format!(
                "A {process_role} process needs its explicit project to reach the {name} owner"
            )));
        }
        return Ok(json!({ "role": "relay", "project": project }));
    }
    Ok(json!({ "role": "local", "project": project }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_read_validate_and_cleanup_record() {
        let dir = std::env::temp_dir().join(format!("tofu-relay-test-{}", random_hex(6).unwrap()));
        let path = dir.join("relay.json");
        let path_s = path.to_string_lossy().into_owned();

        let pub_res = dispatch(
            "runtime.loopback_relay.publish_record",
            &json!({"path": path_s, "format": "test/v1", "port": 12345, "pid": 42}),
        )
        .unwrap();
        let token = pub_res["token"].as_str().unwrap().to_string();
        assert_eq!(token.len(), 64);

        let ep = dispatch(
            "runtime.loopback_relay.read_and_validate_endpoint",
            &json!({"path": path_s, "format": "test/v1", "name": "test"}),
        )
        .unwrap();
        assert_eq!(ep["ok"], true);
        assert_eq!(ep["record"]["port"], 12345);

        let ok_req = dispatch(
            "runtime.loopback_relay.validate_request",
            &json!({
                "request": {"format": "test/v1", "token": token, "method": "read", "params": {}, "keep": true},
                "expected_format": "test/v1",
                "expected_token": token,
                "methods": ["read", "act"],
                "session_methods": ["read"],
            }),
        )
        .unwrap();
        assert_eq!(ok_req["accepted"], true);
        assert_eq!(ok_req["keep"], true);

        let bad_req = dispatch(
            "runtime.loopback_relay.validate_request",
            &json!({
                "request": {"format": "test/v1", "token": "wrong", "method": "read", "params": {}},
                "expected_format": "test/v1",
                "expected_token": token,
                "methods": ["read"],
            }),
        )
        .unwrap();
        assert_eq!(bad_req["accepted"], false);
        assert_eq!(bad_req["response"]["error"], "relay_refused");

        // Wrong token must NOT delete the record.
        let keep_rm = dispatch(
            "runtime.loopback_relay.cleanup_record",
            &json!({"path": path_s, "token": "wrong"}),
        )
        .unwrap();
        assert_eq!(keep_rm["removed"], false);
        assert!(path.exists());

        // Matching token deletes the record.
        let do_rm = dispatch(
            "runtime.loopback_relay.cleanup_record",
            &json!({"path": path_s, "token": token}),
        )
        .unwrap();
        assert_eq!(do_rm["removed"], true);
        assert!(!path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_owner_role_matches_python_errors() {
        let err = dispatch(
            "runtime.loopback_relay.select_owner_role",
            &json!({
                "name": "browser bridge",
                "process_role": "api",
                "owner_role": "api",
                "relay_roles": ["execution", "execution_shard"],
                "project": "",
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err
            .message
            .contains("needs its explicit project to publish its relay"));
    }
}

//! Pure storage request construction, command IDs, and claim horizon parsing.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::strict_nonneg_i64;

pub(crate) fn storage_command_id(label: &str, parts: &[String]) -> String {
    let joined = parts.join("\x1f");
    let digest = hex::encode(Sha256::digest(joined.as_bytes()));
    format!("durable-worker:{label}:{}", &digest[..32])
}

pub fn op_storage_command_id(payload: &Value) -> CoreUtilsResult<Value> {
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    let parts: Vec<String> = payload
        .get("parts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Null => "None".to_string(),
                    Value::Bool(true) => "True".to_string(),
                    Value::Bool(false) => "False".to_string(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(storage_command_id(label, &parts)))
}

pub fn op_build_store_request(payload: &Value) -> CoreUtilsResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "claim_next" => {
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let task_kinds = payload
                .get("task_kinds")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let lease_ms = payload.get("lease_ms").and_then(Value::as_i64).unwrap_or(0);
            let claim_id = payload
                .get("claim_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let cmd_id = storage_command_id("claim", &[worker_id.to_string(), claim_id]);
            Ok(json!({
                "operation": "worker_job.claim_next",
                "write": true,
                "command_id": cmd_id,
                "payload": {
                    "worker_id": worker_id,
                    "task_kinds": task_kinds,
                    "now_ms": now_ms,
                    "lease_ms": lease_ms,
                    "retain_claim": true,
                },
            }))
        }
        "claim_horizon" => {
            let task_kinds = payload
                .get("task_kinds")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            Ok(json!({
                "operation": "worker_job.claim_horizon",
                "write": false,
                "payload": {
                    "task_kinds": task_kinds,
                },
            }))
        }
        "claim_state" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fencing_token = payload
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            Ok(json!({
                "operation": "worker_job.claim_state",
                "write": false,
                "payload": {
                    "task_id": task_id,
                    "worker_id": worker_id,
                    "fencing_token": fencing_token,
                    "now_ms": now_ms,
                },
            }))
        }
        "heartbeat" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fencing_token = payload
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let lease_ms = payload.get("lease_ms").and_then(Value::as_i64).unwrap_or(0);
            let replay_cursor = payload
                .get("replay_cursor")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cmd_id = storage_command_id(
                "heartbeat",
                &[
                    task_id.to_string(),
                    fencing_token.to_string(),
                    now_ms.to_string(),
                ],
            );
            Ok(json!({
                "operation": "worker_job.heartbeat",
                "write": true,
                "command_id": cmd_id,
                "payload": {
                    "task_id": task_id,
                    "worker_id": worker_id,
                    "fencing_token": fencing_token,
                    "now_ms": now_ms,
                    "lease_ms": lease_ms,
                    "replay_cursor": replay_cursor,
                },
            }))
        }
        "complete" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fencing_token = payload
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let terminal_status = payload
                .get("terminal_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let result_ref = payload
                .get("result_ref")
                .and_then(Value::as_str)
                .unwrap_or("");
            let error = payload.get("error").cloned().unwrap_or_else(|| json!({}));
            let replay_cursor = payload
                .get("replay_cursor")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cmd_id = storage_command_id(
                "complete",
                &[
                    task_id.to_string(),
                    fencing_token.to_string(),
                    terminal_status.to_string(),
                    now_ms.to_string(),
                ],
            );
            Ok(json!({
                "operation": "worker_job.complete",
                "write": true,
                "command_id": cmd_id,
                "payload": {
                    "task_id": task_id,
                    "worker_id": worker_id,
                    "fencing_token": fencing_token,
                    "now_ms": now_ms,
                    "terminal_status": terminal_status,
                    "result_ref": result_ref,
                    "error": error,
                    "replay_cursor": replay_cursor,
                },
            }))
        }
        "defer" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fencing_token = payload
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            let outcome_available = payload
                .get("available_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let replay_cursor = payload
                .get("replay_cursor")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let observed_cancel_sequence = payload
                .get("observed_cancel_sequence")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let observed_wake_sequence = payload
                .get("observed_wake_sequence")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(json!({
                "operation": "worker_job.defer",
                "write": true,
                "command_id": Value::Null,
                "payload": {
                    "task_id": task_id,
                    "worker_id": worker_id,
                    "fencing_token": fencing_token,
                    "now_ms": now_ms,
                    "available_at_ms": now_ms.max(outcome_available),
                    "replay_cursor": replay_cursor,
                    "observed_cancel_sequence": observed_cancel_sequence,
                    "observed_wake_sequence": observed_wake_sequence,
                },
            }))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown durable worker store action: {action}"
        ))),
    }
}

pub fn op_parse_claim_horizon(payload: &Value) -> CoreUtilsResult<Value> {
    let malformed = || {
        CoreUtilsError::new(
            "WorkerProtocolError",
            "storage returned a malformed claim horizon",
        )
    };
    let answer = payload
        .get("answer")
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    match answer.get("claimableInMs") {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v) => {
            let delay = strict_nonneg_i64(v).ok_or_else(malformed)?;
            Ok(json!(delay))
        }
    }
}

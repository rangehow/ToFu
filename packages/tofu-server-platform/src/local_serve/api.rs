#![forbid(unsafe_code)]
//! Pure-Rust orchestration policy, slugging, status reconciliation, and response shaping
//! (`lib/local_serve/api.py`).

use crate::error::{RpcError, RpcResult};
use crate::local_serve::diagnose::diagnose_failure;
use crate::local_serve::plan::ENGINE_SPEC_LIST;
use serde_json::{json, Map, Value};

const ORPHAN_ERROR: &str = "Tofu 服务重启导致部署中断；可重新发起部署";

fn parse_positive_user_id(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().filter(|&id| id > 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&id| id > 0),
        _ => None,
    }
}

pub fn check_personal_owner(
    owner_user_id: i64,
    personal_user_id: i64,
    mode: &str,
) -> RpcResult<Value> {
    if mode != "personal" || owner_user_id != personal_user_id {
        return Err(RpcError::value_error(
            "托管本地模型当前仅支持 personal 模式的本机所有者；多用户部署尚未启用主机资源仲裁",
        ));
    }
    Ok(json!({"owner": owner_user_id}))
}

pub fn evaluate_row_owner(record: &Value, owner: i64) -> Value {
    match record.get("owner_user_id") {
        None | Some(Value::Null) => json!({"action": "stamp", "owner": owner}),
        Some(v) => match parse_positive_user_id(v) {
            Some(recorded) if recorded == owner => json!({"action": "allow"}),
            _ => json!({"action": "deny"}),
        },
    }
}

pub fn instance_id_for_plan(plan: &Value) -> Value {
    let served = plan
        .get("served_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("model");
    let slug: String = served
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .take(32)
        .collect();
    let engine = plan.get("engine").and_then(Value::as_str).unwrap_or("");
    Value::String(format!("ls_{engine}_{slug}"))
}

fn value_or_empty_array(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => Value::Array(Vec::new()),
    }
}

pub fn build_planned_record(
    plan: &Value,
    instance_id: &str,
    owner_user_id: i64,
    tenant_id: &str,
    existing: Option<&Value>,
) -> Value {
    if let Some(ex) = existing.filter(|v| v.is_object()) {
        if ex.get("status").and_then(Value::as_str) == Some("running") {
            let url = ex.get("base_url").and_then(Value::as_str).unwrap_or("");
            return json!({
                "ok": false,
                "stage": "create",
                "error": format!("该模型的托管实例已在运行（{url}）"),
                "instance": ex,
            });
        }
    }
    json!({
        "ok": true,
        "record": {
            "id": instance_id,
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "engine": plan.get("engine").cloned().unwrap_or(Value::Null),
            "model_path": plan.get("model_path").cloned().unwrap_or(Value::Null),
            "served_name": plan.get("served_name").cloned().unwrap_or(Value::Null),
            "port": plan.get("port").cloned().unwrap_or(Value::Null),
            "base_url": plan.get("base_url").cloned().unwrap_or(Value::Null),
            "argv": plan.get("argv").cloned().unwrap_or_else(|| json!([])),
            "env": plan.get("env").cloned().unwrap_or_else(|| json!({})),
            "tier": plan.get("tier").cloned().unwrap_or(Value::Null),
            "notes": value_or_empty_array(plan.get("notes")),
            "degrade": value_or_empty_array(plan.get("degrade")),
            "setup_steps": value_or_empty_array(plan.get("setup_steps")),
            "degrade_index": 0,
            "status": "planned",
            "pid": null,
            "provider_id": null,
            "last_error": null,
        }
    })
}

pub fn reconcile_deployment_status(status: &Value, inflight: bool) -> Value {
    let mut map = status.as_object().cloned().unwrap_or_default();
    let cur_status = map.get("status").and_then(Value::as_str).unwrap_or("");
    let mut reconcile_orphan = false;
    if matches!(cur_status, "installing" | "starting") && !inflight {
        reconcile_orphan = true;
        map.insert("status".into(), Value::String("failed".into()));
        map.insert("last_error".into(), Value::String(ORPHAN_ERROR.into()));
    }
    if map.get("status").and_then(Value::as_str) == Some("failed") {
        let tail = map.get("log_tail").cloned();
        let snapshot = Value::Object(map.clone());
        let diag = diagnose_failure(Some(&snapshot), tail.as_ref());
        map.insert("diagnosis".into(), diag);
    }
    json!({
        "status": Value::Object(map),
        "reconcile_orphan": reconcile_orphan,
        "orphan_error": ORPHAN_ERROR,
    })
}

pub fn list_deployments_response(instances: &Value) -> Value {
    let mut engines = Map::new();
    for spec in ENGINE_SPEC_LIST {
        engines.insert(spec.id.to_string(), Value::String(spec.display.to_string()));
    }
    json!({
        "ok": true,
        "instances": instances,
        "engines": engines,
    })
}

pub fn prepare_response(
    inspection: &Value,
    hardware: Option<&Value>,
    plan: Option<&Value>,
    port_error: Option<&str>,
    no_port: bool,
) -> Value {
    if !matches!(
        inspection.get("format").and_then(Value::as_str),
        Some("hf" | "gguf")
    ) {
        return json!({
            "ok": false,
            "stage": "inspect",
            "error": inspection.get("error").cloned().unwrap_or(Value::Null),
            "inspection": inspection,
        });
    }
    let hw = hardware.cloned().unwrap_or_else(|| json!({}));
    if let Some(err) = port_error {
        return json!({
            "ok": false,
            "stage": "plan",
            "error": format!("无法分配本地监听端口: {err}"),
            "inspection": inspection,
            "hardware": hw,
        });
    }
    if no_port {
        return json!({
            "ok": false,
            "stage": "plan",
            "error": "本机没有可绑定的用户 TCP 端口",
            "inspection": inspection,
            "hardware": hw,
        });
    }
    let pl = plan.cloned().unwrap_or_else(|| json!({}));
    if !pl.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return json!({
            "ok": false,
            "stage": "plan",
            "error": pl.get("error").cloned().unwrap_or(Value::Null),
            "inspection": inspection,
            "hardware": hw,
        });
    }
    json!({
        "ok": true,
        "inspection": inspection,
        "hardware": hw,
        "plan": pl,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_policy_and_legacy_stamp() {
        assert!(check_personal_owner(1, 1, "personal").is_ok());
        assert!(check_personal_owner(1, 1, "distributed").is_err());
        assert!(check_personal_owner(2, 1, "personal").is_err());

        assert_eq!(
            evaluate_row_owner(&json!({"id": "ls_1"}), 1)["action"],
            "stamp"
        );
        assert_eq!(
            evaluate_row_owner(&json!({"id": "ls_1", "owner_user_id": 1}), 1)["action"],
            "allow"
        );
        assert_eq!(
            evaluate_row_owner(&json!({"id": "ls_1", "owner_user_id": "not-an-id"}), 1)["action"],
            "deny"
        );
    }

    #[test]
    fn slug_and_orphan_reconciliation() {
        let id = instance_id_for_plan(&json!({"engine": "vllm", "served_name": "Qwen3 8B/v1"}));
        assert_eq!(id, "ls_vllm_qwen3-8b-v1");

        let rec = reconcile_deployment_status(
            &json!({"ok": true, "id": "ls_1", "status": "starting", "engine": "vllm", "log_tail": ""}),
            false,
        );
        assert_eq!(rec["reconcile_orphan"], true);
        assert_eq!(rec["status"]["status"], "failed");
        assert_eq!(rec["status"]["diagnosis"]["kind"], "interrupted");
    }
}

#![forbid(unsafe_code)]
//! Pure-Rust provider ID formatting, display naming, pre-validation, and result shaping
//! (`lib/local_serve/_register.py`).

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

pub fn provider_id_for_record(record: &Value) -> RpcResult<String> {
    let engine = record
        .get("engine")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("engine"))?;
    let port_val = record
        .get("port")
        .ok_or_else(|| RpcError::key_error("port"))?;
    let port = match port_val {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| RpcError::value_error("invalid port"))?,
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| RpcError::value_error("invalid port"))?,
        _ => return Err(RpcError::value_error("invalid port")),
    };
    Ok(format!("managed_{engine}_{port}"))
}

pub fn register_prepare(record: &Value) -> Value {
    let base_url = record
        .get("base_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match base_url {
        Some(url) => json!({"ok": true, "base_url": url}),
        None => json!({"ok": false, "error": "实例缺少 base_url"}),
    }
}

pub fn register_upsert_plan(record: &Value, models_count: usize) -> RpcResult<Value> {
    if models_count == 0 {
        return Ok(json!({"ok": false, "error": "服务已就绪但未列出任何模型"}));
    }
    let provider_id = provider_id_for_record(record)?;
    let label = record
        .get("served_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| record.get("engine").and_then(Value::as_str))
        .unwrap_or("");
    let display_name = format!("{label} (本机托管)");
    Ok(json!({
        "ok": true,
        "provider_id": provider_id,
        "display_name": display_name,
    }))
}

pub fn register_result(
    provider_id: &str,
    n_models: usize,
    effective_url: &str,
    revision: &Value,
    changed: bool,
) -> Value {
    json!({
        "ok": true,
        "provider_id": provider_id,
        "n_models": n_models,
        "effective_url": effective_url,
        "model_routing_revision": revision,
        "changed": changed,
    })
}

pub fn unregister_plan(record: &Value) -> RpcResult<Value> {
    let provider_id = match record.get("provider_id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => provider_id_for_record(record)?,
    };
    Ok(json!({"provider_id": provider_id}))
}

pub fn unregister_result(changed: bool, provider_id: &str, revision: &Value) -> Value {
    json!({
        "ok": changed,
        "provider_id": provider_id,
        "model_routing_revision": revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_id_and_plans() {
        let rec = json!({
            "id": "ls_vllm_m",
            "engine": "vllm",
            "served_name": "M",
            "port": 18100,
            "base_url": "http://127.0.0.1:18100/v1",
        });
        assert_eq!(provider_id_for_record(&rec).unwrap(), "managed_vllm_18100");
        assert_eq!(register_prepare(&rec)["ok"], true);
        assert_eq!(register_prepare(&json!({}))["ok"], false);

        let empty = register_upsert_plan(&rec, 0).unwrap();
        assert_eq!(empty["ok"], false);

        let plan = register_upsert_plan(&rec, 1).unwrap();
        assert_eq!(plan["ok"], true);
        assert_eq!(plan["provider_id"], "managed_vllm_18100");
        assert_eq!(plan["display_name"], "M (本机托管)");

        let unreg = unregister_plan(&rec).unwrap();
        assert_eq!(unreg["provider_id"], "managed_vllm_18100");
    }
}

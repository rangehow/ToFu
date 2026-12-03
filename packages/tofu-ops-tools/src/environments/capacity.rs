#![forbid(unsafe_code)]
//! Pure queue-summary normalization (`tofu_environments.capacity`).

use crate::error::{RpcError, RpcResult};
use serde_json::{Map, Value};

pub fn queue_resources(payload: &Value) -> RpcResult<Value> {
    let response = payload.get("response").unwrap_or(&Value::Null);
    let expected_queue = payload.get("expected_queue").unwrap_or(&Value::Null);
    let Some(resp_obj) = response.as_object() else {
        return Err(RpcError::value_error("Queue identity and summary required"));
    };
    let actual_queue = resp_obj.get("queue").unwrap_or(&Value::Null);
    if actual_queue != expected_queue {
        return Err(RpcError::value_error("Queue identity and summary required"));
    }
    let Some(summary) = resp_obj.get("summary").and_then(Value::as_object) else {
        return Err(RpcError::value_error("Queue identity and summary required"));
    };
    let empty_gpu = Map::new();
    let gpu = match summary.get("gpu") {
        None => &empty_gpu,
        Some(Value::Object(m)) => m,
        Some(_) => return Err(RpcError::value_error("Invalid GPU summary")),
    };
    let mut resources = Vec::with_capacity(gpu.len() + 2);
    for (name, values) in gpu {
        let Some(vals) = values.as_object() else {
            return Err(RpcError::value_error("Invalid GPU resource"));
        };
        let mut entry = Map::new();
        entry.insert("kind".to_string(), Value::String("gpu".to_string()));
        entry.insert("name".to_string(), Value::String(name.clone()));
        entry.insert("unit".to_string(), Value::String("count".to_string()));
        entry.insert(
            "total".to_string(),
            vals.get("total").cloned().unwrap_or(Value::Null),
        );
        entry.insert(
            "allocated".to_string(),
            vals.get("allocated").cloned().unwrap_or(Value::Null),
        );
        entry.insert(
            "available".to_string(),
            vals.get("remain").cloned().unwrap_or(Value::Null),
        );
        if let Some(pending) = vals.get("pending") {
            entry.insert("pending".to_string(), pending.clone());
        }
        resources.push(Value::Object(entry));
    }
    for (kind, name, unit, suffix) in [
        ("cpu", "vcores", "count", ""),
        ("memory", "memory", "MiB", "_mb"),
    ] {
        let mut entry = Map::new();
        entry.insert("kind".to_string(), Value::String(kind.to_string()));
        entry.insert("name".to_string(), Value::String(name.to_string()));
        entry.insert("unit".to_string(), Value::String(unit.to_string()));
        entry.insert(
            "total".to_string(),
            summary
                .get(&format!("{name}_total{suffix}"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        entry.insert(
            "allocated".to_string(),
            summary
                .get(&format!("{name}_allocated{suffix}"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        entry.insert(
            "available".to_string(),
            summary
                .get(&format!("{name}_remain{suffix}"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        resources.push(Value::Object(entry));
    }
    Ok(Value::Array(resources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_gpu_cpu_memory_with_optional_pending() {
        let out = queue_resources(&json!({
            "expected_queue": "q1",
            "response": {
                "queue": "q1",
                "summary": {
                    "gpu": {
                        "A100": {"total": 8, "allocated": 3, "remain": 5, "pending": 1},
                        "H100": {"total": 4, "allocated": 0, "remain": 4}
                    },
                    "vcores_total": 64, "vcores_allocated": 16, "vcores_remain": 48,
                    "memory_total_mb": 1024, "memory_allocated_mb": 256, "memory_remain_mb": 768
                }
            }
        }))
        .unwrap();
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0]["name"], "A100");
        assert_eq!(arr[0]["pending"], 1);
        assert!(arr[1].get("pending").is_none());
        assert_eq!(arr[2]["kind"], "cpu");
        assert_eq!(arr[2]["available"], 48);
        assert_eq!(arr[3]["unit"], "MiB");
        assert_eq!(arr[3]["total"], 1024);
    }

    #[test]
    fn rejects_invalid_queue_and_gpu_shapes() {
        let err = queue_resources(&json!({
            "expected_queue": "q1",
            "response": {"queue": "q2", "summary": {}}
        }))
        .unwrap_err();
        assert_eq!(err.message, "Queue identity and summary required");

        let err2 = queue_resources(&json!({
            "expected_queue": "q1",
            "response": {"queue": "q1", "summary": {"gpu": null}}
        }))
        .unwrap_err();
        assert_eq!(err2.message, "Invalid GPU summary");

        let err3 = queue_resources(&json!({
            "expected_queue": "q1",
            "response": {"queue": "q1", "summary": {"gpu": {"A100": 4}}}
        }))
        .unwrap_err();
        assert_eq!(err3.message, "Invalid GPU resource");
    }
}

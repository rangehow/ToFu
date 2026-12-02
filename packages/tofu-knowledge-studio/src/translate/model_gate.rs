//! Model gate aggregate snapshot builder (`lib/translate/model_gate.py`).
//!
//! `RLock` and `slot()` context-manager lifecycle stay in Python.

use crate::error::StudioResult;
use serde_json::{json, Value};

pub fn op_model_gate_snapshot(payload: &Value) -> StudioResult<Value> {
    let active = payload.get("active").and_then(Value::as_i64).unwrap_or(0);
    let acquired = payload.get("acquired").and_then(Value::as_i64).unwrap_or(0);
    let cancelled_waits = payload
        .get("cancelled_waits")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let peak_active = payload
        .get("peak_active")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(json!({
        "capacity": 0,
        "waitingCapacity": 0,
        "active": active,
        "waiting": 0,
        "acquired": acquired,
        "cancelledWaits": cancelled_waits,
        "rejectedWaits": 0,
        "peakActive": peak_active,
        "peakWaiting": 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_gate_snapshot() {
        let snap = op_model_gate_snapshot(&json!({
            "active": 2,
            "acquired": 10,
            "cancelled_waits": 1,
            "peak_active": 5,
        }))
        .unwrap();
        assert_eq!(snap["capacity"], 0);
        assert_eq!(snap["active"], 2);
        assert_eq!(snap["acquired"], 10);
        assert_eq!(snap["cancelledWaits"], 1);
        assert_eq!(snap["peakActive"], 5);
        assert_eq!(snap["waiting"], 0);
    }
}

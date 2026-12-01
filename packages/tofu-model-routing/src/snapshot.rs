//! Route diagnostics snapshot construction and byte-budget trimming, ported from
//! `lib/model_routing/route_snapshot.py`.

use serde_json::{json, Map, Value};

use crate::rpc::RoutingError;

pub const MAX_ROUTE_SNAPSHOT_BYTES: usize = 16 * 1024;

fn py_json_dumps_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(_) => serde_json::to_string(value).map_or(2, |s| s.len()),
        Value::Array(arr) => {
            if arr.is_empty() {
                2
            } else {
                2 + arr.iter().map(py_json_dumps_len).sum::<usize>() + 2 * (arr.len() - 1)
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                let mut total = 2 + 2 * (map.len() - 1);
                for (k, v) in map {
                    total += serde_json::to_string(k).map_or(2, |s| s.len());
                    total += 2; // ": "
                    total += py_json_dumps_len(v);
                }
                total
            }
        }
    }
}

pub fn bounded_text(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_route_snapshot(
    selected_model: Value,
    provider_scoped_selection: Value,
    preferred_provider_id: &str,
    actual_model: Value,
    provider_id: &str,
    offering_id: &str,
    deployment_id: &str,
    connection_id: &str,
    credential: Value,
    wire_model_id: &str,
    mut transitions: Vec<Value>,
    mut degradation_reasons: Vec<Value>,
    recorded_at: f64,
) -> Result<Value, RoutingError> {
    let build = |trans: &[Value], degs: &[Value]| -> Value {
        let mut obj = Map::new();
        obj.insert(
            "contract_version".into(),
            Value::String("tofu.route-snapshot/v2".into()),
        );
        obj.insert("selected_model".into(), selected_model.clone());
        obj.insert(
            "provider_scoped_selection".into(),
            provider_scoped_selection.clone(),
        );
        obj.insert(
            "preferred_provider_id".into(),
            Value::String(preferred_provider_id.to_owned()),
        );
        obj.insert("actual_model".into(), actual_model.clone());
        obj.insert("provider_id".into(), Value::String(provider_id.to_owned()));
        obj.insert("offering_id".into(), Value::String(offering_id.to_owned()));
        obj.insert(
            "deployment_id".into(),
            Value::String(deployment_id.to_owned()),
        );
        obj.insert(
            "connection_id".into(),
            Value::String(connection_id.to_owned()),
        );
        obj.insert("credential".into(), credential.clone());
        obj.insert(
            "wire_model_id".into(),
            Value::String(wire_model_id.to_owned()),
        );
        obj.insert("transitions".into(), Value::Array(trans.to_vec()));
        obj.insert("degradation_reasons".into(), Value::Array(degs.to_vec()));
        obj.insert(
            "recorded_at".into(),
            serde_json::Number::from_f64(recorded_at)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        );
        Value::Object(obj)
    };

    loop {
        let snap = build(&transitions, &degradation_reasons);
        if py_json_dumps_len(&snap) <= MAX_ROUTE_SNAPSHOT_BYTES {
            return Ok(snap);
        }
        if !transitions.is_empty() {
            transitions.remove(0);
        } else if !degradation_reasons.is_empty() {
            degradation_reasons.pop();
        } else {
            return Err(
                RoutingError::routing("RouteSnapshot exceeds its resource budget")
                    .with_kind("route_snapshot_resource_budget_exceeded"),
            );
        }
    }
}

pub fn legacy_route_snapshot(model_id: &str, provider_id: &str, route_id: &str) -> Value {
    let actual_model = if model_id.is_empty() {
        Value::Null
    } else {
        json!({
            "creator_id": "legacy",
            "model_id": bounded_text(model_id, 256),
        })
    };
    json!({
        "contract_version": "tofu.route-snapshot/v2",
        "legacy": true,
        "selected_model": Value::Null,
        "provider_scoped_selection": Value::Null,
        "preferred_provider_id": bounded_text(provider_id, 256),
        "actual_model": actual_model,
        "provider_id": bounded_text(provider_id, 256),
        "offering_id": "",
        "deployment_id": bounded_text(route_id, 256),
        "connection_id": "",
        "credential": Value::Null,
        "wire_model_id": bounded_text(model_id, 256),
        "transitions": [],
        "degradation_reasons": ["legacy_turn_projection"],
        "recorded_at": 0.0,
    })
}

//! Interaction-mode runtime normalization and generated Turn identity.

use serde_json::{Map, Value};

use crate::util::is_truthy;

fn runtime_flow_selected(map: &Map<String, Value>) -> bool {
    if let Some(s) = map.get("activeFlow").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return true;
        }
    }
    ["flowDefinition", "flowBuiltin", "flowId"]
        .iter()
        .any(|&k| is_truthy(map.get(k)))
}

fn normalize_interaction_mode_runtime_config(cfg: Option<&Value>) -> Map<String, Value> {
    let mut result = cfg.and_then(Value::as_object).cloned().unwrap_or_default();
    result.remove("endpointMode");
    result.remove("endpointEnabled");
    if result.get("planMode") == Some(&Value::Bool(true)) {
        result.insert("humanGuidanceEnabled".to_string(), Value::Bool(true));
        result.insert("autopilot".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("activeFlow".to_string(), Value::String(String::new()));
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
        result.remove("flowDefinition");
        result.remove("flowBuiltin");
        result.remove("flowId");
        return result;
    }
    if runtime_flow_selected(&result) {
        result.insert("autopilot".to_string(), Value::Bool(false));
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("autopilot") == Some(&Value::Bool(true))
        || result.get("autopilotEnabled") == Some(&Value::Bool(true))
    {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("delegateMode") == Some(&Value::Bool(true)) {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
    }
    result
}

/// Resolve `(actor, kind)` for a generated Turn under the selected interaction mode.
pub fn interaction_mode_generated_turn_identity(
    cfg: Option<&Value>,
) -> (&'static str, &'static str) {
    let normalized = normalize_interaction_mode_runtime_config(cfg);
    if normalized.get("planMode") == Some(&Value::Bool(true)) {
        return ("planner", "plan");
    }
    if runtime_flow_selected(&normalized) {
        return ("assistant", "flow_node");
    }
    ("assistant", "reply")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_turn_identity_with_plan_mode_precedence() {
        assert_eq!(
            interaction_mode_generated_turn_identity(None),
            ("assistant", "reply")
        );
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(
                &json!({"planMode": true, "activeFlow": "review"})
            )),
            ("planner", "plan")
        );
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(
                &json!({"planMode": false, "activeFlow": "review"})
            )),
            ("assistant", "flow_node")
        );
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(&json!({"flowId": "flow-1"}))),
            ("assistant", "flow_node")
        );
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(&json!({"activeFlow": "   "}))),
            ("assistant", "reply")
        );
    }
}

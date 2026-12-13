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

    #[test]
    fn normalizes_all_mode_precedence_tiers_and_strips_endpoint_keys() {
        // planMode wins over everything and disables flow, autopilot, imageGen, delegate, and endpoint keys.
        let plan_cfg = normalize_interaction_mode_runtime_config(Some(&json!({
            "planMode": true,
            "autopilot": true,
            "autopilotEnabled": true,
            "imageGenMode": true,
            "delegateMode": true,
            "activeFlow": "review",
            "flowDefinition": {"nodes": []},
            "flowBuiltin": "b",
            "flowId": "f1",
            "endpointMode": true,
            "endpointEnabled": true
        })));
        assert_eq!(plan_cfg["humanGuidanceEnabled"], true);
        assert_eq!(plan_cfg["autopilot"], false);
        assert_eq!(plan_cfg["autopilotEnabled"], false);
        assert_eq!(plan_cfg["imageGenMode"], false);
        assert_eq!(plan_cfg["delegateMode"], false);
        assert_eq!(plan_cfg["activeFlow"], "");
        assert!(plan_cfg.get("flowDefinition").is_none());
        assert!(plan_cfg.get("flowBuiltin").is_none());
        assert!(plan_cfg.get("flowId").is_none());
        assert!(plan_cfg.get("endpointMode").is_none());
        assert!(plan_cfg.get("endpointEnabled").is_none());

        // Flow beats autopilot/imageGen/delegate.
        let flow_cfg = normalize_interaction_mode_runtime_config(Some(&json!({
            "flowBuiltin": "goal",
            "autopilot": true,
            "imageGenMode": true,
            "delegateMode": true
        })));
        assert_eq!(flow_cfg["autopilot"], false);
        assert_eq!(flow_cfg["imageGenMode"], false);
        assert_eq!(flow_cfg["delegateMode"], false);
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(&json!({"flowDefinition": {"id": "d"}}))),
            ("assistant", "flow_node")
        );

        // Autopilot beats imageGen/delegate, delegate beats imageGen, non-object yields default reply.
        let ap_cfg = normalize_interaction_mode_runtime_config(Some(&json!({
            "autopilotEnabled": true,
            "imageGenMode": true,
            "delegateMode": true
        })));
        assert_eq!(ap_cfg["imageGenMode"], false);
        assert_eq!(ap_cfg["delegateMode"], false);

        let del_cfg = normalize_interaction_mode_runtime_config(Some(&json!({
            "delegateMode": true,
            "imageGenMode": true
        })));
        assert_eq!(del_cfg["imageGenMode"], false);
        assert_eq!(del_cfg["delegateMode"], true);

        assert_eq!(
            interaction_mode_generated_turn_identity(Some(&json!("not-an-object"))),
            ("assistant", "reply")
        );
    }
}

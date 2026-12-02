//! Owner-scoped browser capability availability projections (`lib/browser/availability.py`).

use serde_json::{json, Value};
use std::collections::HashSet;

pub fn extension_availability_payload(owner_user_id: i64, state: &str) -> Value {
    if owner_user_id <= 0 {
        return json!({
            "capability": "browser_extension",
            "namespace": "browser",
            "available": false,
            "reason_code": "browser_owner_required",
            "message": "Browser extension tools require an authenticated owner.",
            "recovery_hint": "Use an authenticated browser session.",
        });
    }
    if matches!(state, "unknown" | "status_unknown") {
        return json!({
            "capability": "browser_extension",
            "namespace": "browser",
            "available": false,
            "reason_code": "browser_extension_status_unknown",
            "message": "Browser extension connection status could not be read; this does not prove that the extension is disconnected.",
            "recovery_hint": "Check the server browser-bridge diagnostics and retry after recovery. Tool authority is unchanged.",
        });
    }
    let connected = state == "connected";
    json!({
        "capability": "browser_extension",
        "namespace": "browser",
        "available": connected,
        "reason_code": if connected { "browser_extension_connected" } else { "browser_extension_disconnected" },
        "message": if connected {
            "Browser extension connected for this user."
        } else {
            "Browser extension tools exist, but no usable extension is connected for this user."
        },
        "recovery_hint": if connected {
            ""
        } else {
            "Ask the user to check the Tofu server URL and authentication in the browser extension, then reconnect. The backend cannot read the URL configured in a disconnected extension. Availability is checked again on the next model round; do not repeat the same search until the connection changes."
        },
    })
}

pub fn search_availability_classify(
    query: &str,
    namespace: &str,
    catalog_names: &[String],
    known_names: &[String],
    preview_names: &[String],
    base_evidence: Option<&Value>,
) -> Value {
    let trimmed = query.trim().to_lowercase();
    let normalized = trimmed.strip_prefix('+').unwrap_or(&trimmed);
    let ns_match = namespace.trim().eq_ignore_ascii_case("browser")
        || normalized.contains("browser")
        || normalized.contains("浏览器");
    if !ns_match {
        return json!({"action": "none"});
    }
    if preview_names.iter().any(|p| p == normalized) {
        return json!({"action": "none"});
    }
    let catalog_set: HashSet<&str> = catalog_names.iter().map(String::as_str).collect();
    let known_set: HashSet<&str> = known_names.iter().map(String::as_str).collect();
    let any_known_in_catalog = known_set.iter().any(|k| catalog_set.contains(k));
    if catalog_set.contains(normalized) || (!known_set.contains(normalized) && any_known_in_catalog)
    {
        return json!({"action": "none"});
    }
    let Some(ev) = base_evidence.filter(|v| !v.is_null()) else {
        return json!({"action": "need_evidence", "normalized": normalized});
    };
    let mut out = ev.as_object().cloned().unwrap_or_default();
    if out
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("available".into(), Value::Bool(false));
        out.insert(
            "reason_code".into(),
            Value::String("browser_tools_outside_task_catalog".to_owned()),
        );
        out.insert(
            "message".into(),
            Value::String(
                "The browser extension is connected, but its tools are not authorized in this task catalog.".to_owned(),
            ),
        );
        out.insert(
            "recovery_hint".into(),
            Value::String(
                "Check this task's tool settings and execution policy. A connection does not grant tool authority.".to_owned(),
            ),
        );
    }
    if known_set.contains(normalized) {
        out.insert("tool_name".into(), Value::String(normalized.to_owned()));
    }
    json!({"action": "evidence", "evidence": Value::Object(out)})
}

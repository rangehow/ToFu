//! Site-adapter validation, health projection, workflow contracts, session tokens, and site-tool
//! argument checks (`lib/browser/adapters.py`, `workflow_contract.py`, `workflows.py`, `site_tool.py`).

use base64::{engine::general_purpose::URL_SAFE, Engine as _};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use crate::error::BrowserError;
use crate::protocol::is_known_capability;
use crate::url_util::{matches_site_domain, normalize_domain, val_to_str};

pub const WORKFLOW_MAX_DURATION_S: i64 = 120;

static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").expect("slug regex"));

static WEB_OPERATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^A-Za-z0-9_])(?:site|filetype|ext|inurl|allinurl|intitle|allintitle|intext|allintext|before|after|cache|related|source):",
    )
    .expect("web op regex")
});

pub fn validate_adapter_command(cmd: &Value) -> Result<(), BrowserError> {
    let Some(m) = cmd.as_object() else {
        return Err(BrowserError::adapter_validation(
            "command name and schemas are required",
        ));
    };
    let access = m.get("access").and_then(Value::as_str).unwrap_or("");
    if !matches!(access, "read" | "write") {
        return Err(BrowserError::adapter_validation(
            "command access must be read or write",
        ));
    }
    let session = m.get("session").and_then(Value::as_str).unwrap_or("");
    if !matches!(session, "ephemeral" | "persistent") {
        return Err(BrowserError::adapter_validation(
            "command session must be ephemeral or persistent",
        ));
    }
    let name = m.get("name").and_then(Value::as_str).unwrap_or("");
    let in_schema = m.get("input_schema").and_then(Value::as_object);
    let out_schema = m.get("output_schema").and_then(Value::as_object);
    if name.is_empty() || in_schema.is_none() || out_schema.is_none() {
        return Err(BrowserError::adapter_validation(
            "command name and schemas are required",
        ));
    }
    let in_type = in_schema
        .unwrap()
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("object");
    if in_type != "object" {
        return Err(BrowserError::adapter_validation(
            "command input schema must be an object",
        ));
    }
    let out_type = out_schema
        .unwrap()
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(
        out_type,
        "object" | "array" | "string" | "number" | "integer" | "boolean"
    ) {
        return Err(BrowserError::adapter_validation(
            "command output schema needs a supported type",
        ));
    }
    if let Some(caps) = m.get("required_capabilities").and_then(Value::as_array) {
        let mut unknown = BTreeSet::new();
        for c in caps {
            let cs = val_to_str(Some(c));
            if !is_known_capability(&cs) {
                unknown.insert(cs);
            }
        }
        if !unknown.is_empty() {
            let list: Vec<String> = unknown.into_iter().collect();
            return Err(BrowserError::adapter_validation(format!(
                "unknown browser capabilities: {}",
                list.join(", ")
            )));
        }
    }
    for (field, cap) in [("min_interval_s", 60i64), ("cooldown_s", 600i64)] {
        match m.get(field) {
            Some(Value::Number(n)) if n.as_i64().is_some_and(|v| (0..=cap).contains(&v)) => {}
            _ => {
                return Err(BrowserError::adapter_validation(
                    "invalid native pacing bounds",
                ))
            }
        }
    }
    let wmode = m.get("window_mode").and_then(Value::as_str).unwrap_or("");
    if !matches!(wmode, "background" | "active" | "current") {
        return Err(BrowserError::adapter_validation(
            "unsupported adapter window mode",
        ));
    }
    match m.get("timeout") {
        Some(Value::Number(n)) if n.as_i64().is_some() => {
            let t = n.as_i64().unwrap();
            if !(1..=300).contains(&t) {
                return Err(BrowserError::adapter_validation(
                    "command timeout must be between 1 and 300 seconds",
                ));
            }
        }
        _ => {
            return Err(BrowserError::adapter_validation(
                "command timeout must be an integer",
            ))
        }
    }
    Ok(())
}

pub fn validate_site_adapter(
    id: &str,
    domains: &[String],
    command_names: &[String],
) -> Result<(), BrowserError> {
    if id.is_empty() || domains.is_empty() || command_names.is_empty() {
        return Err(BrowserError::adapter_validation(
            "adapter id, domains, and commands are required",
        ));
    }
    if !SLUG_RE.is_match(id) {
        return Err(BrowserError::adapter_validation(
            "adapter id must be a lowercase slug",
        ));
    }
    if domains.iter().any(|d| normalize_domain(d).is_empty()) {
        return Err(BrowserError::adapter_validation(
            "adapter domains must be valid hostnames",
        ));
    }
    let unique: HashSet<&str> = command_names.iter().map(String::as_str).collect();
    if unique.len() != command_names.len() {
        return Err(BrowserError::adapter_validation(format!(
            "duplicate command in adapter {id}"
        )));
    }
    Ok(())
}

pub fn validate_adapter_invocation_inputs(
    command_name: &str,
    params: &Value,
    adapter_domains: &[String],
) -> Result<String, BrowserError> {
    let map = params
        .as_object()
        .ok_or_else(|| BrowserError::adapter_validation("adapter params must be an object"))?;
    if command_name == "search" && map.contains_key("query") {
        let query = val_to_str(map.get("query"));
        if query.trim().is_empty() || WEB_OPERATOR_RE.is_match(&query) {
            return Err(BrowserError::adapter_validation(
                "Native site search does not accept web operators; use native keywords or a scoped web engine. Constraints are never silently stripped.",
            ));
        }
    }
    let url_param = val_to_str(map.get("url"));
    let first_domain = adapter_domains.first().map(String::as_str).unwrap_or("");
    let target_domain = normalize_domain(if !url_param.is_empty() {
        &url_param
    } else {
        first_domain
    });
    if !url_param.is_empty() && !matches_site_domain(&url_param, adapter_domains) {
        let shown = if target_domain.is_empty() {
            "invalid URL"
        } else {
            &target_domain
        };
        return Err(BrowserError::adapter_validation(format!(
            "URL is outside adapter domains: {shown}"
        )));
    }
    Ok(target_domain)
}

pub fn compute_adapter_health(info: &Value, required_caps: &[String]) -> Value {
    let client_id = info.get("client_id").and_then(Value::as_str).unwrap_or("");
    if client_id.is_empty() {
        return json!({
            "status": "offline",
            "healthy": false,
            "missing_capabilities": [],
            "client_id": "",
        });
    }
    let available: HashSet<&str> = info
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut missing = BTreeSet::new();
    for cap in required_caps {
        if !available.contains(cap.as_str()) {
            missing.insert(cap.clone());
        }
    }
    let missing_vec: Vec<String> = missing.into_iter().collect();
    let healthy = missing_vec.is_empty();
    json!({
        "status": if healthy { "ready" } else { "upgrade_required" },
        "healthy": healthy,
        "missing_capabilities": missing_vec,
        "client_id": client_id,
        "protocol_version": info.get("protocol_version").cloned().unwrap_or(Value::Null),
        "profile": info.get("profile").and_then(Value::as_str).unwrap_or(""),
    })
}

pub fn workflow_contract_schemas() -> Value {
    let workflow_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["steps"],
        "properties": {
            "timeout_s": {"type": "integer", "minimum": 1, "maximum": WORKFLOW_MAX_DURATION_S},
            "steps": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "operation"],
                    "properties": {
                        "id": {"type": "string", "pattern": "^[a-z][a-z0-9_]{0,31}$"},
                        "operation": {"type": "string", "maxLength": 64},
                        "params": {"type": "object", "maxProperties": 16},
                        "foreach": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["step", "field", "parameter"],
                            "properties": {
                                "step": {"type": "string", "maxLength": 32},
                                "field": {"type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,63}$"},
                                "parameter": {"type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,63}$"},
                                "limit": {"type": "integer", "minimum": 1},
                                "parallelism": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "Optional caller-selected concurrent reads; omitted reads start on demand."
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    let workflow_tool_schema = json!({
        "type": "object",
        "required": ["steps"],
        "additionalProperties": false,
        "properties": {
            "timeout_s": {"type": "integer", "minimum": 1, "maximum": WORKFLOW_MAX_DURATION_S},
            "steps": {
                "type": "array",
                "minItems": 1,
                "items": {"type": "object"}
            }
        },
        "description": "Bounded read plan. Inspect a site for workflow_schema and examples."
    });
    json!({
        "MAX_DURATION_S": WORKFLOW_MAX_DURATION_S,
        "SESSION_REF_SCHEMA": {
            "type": "string",
            "minLength": 1,
            "maxLength": 1024,
            "description": "Routing reference returned by action=status; never a credential."
        },
        "SESSION_SCHEMA": {
            "type": "object",
            "additionalProperties": false,
            "required": ["owner", "device", "profile", "site", "expires_at"],
            "properties": {
                "owner": {"type": "string", "maxLength": 256},
                "device": {"type": "string", "maxLength": 256},
                "profile": {"type": "string", "maxLength": 256},
                "site": {"type": "string", "maxLength": 256},
                "expires_at": {"type": "number"}
            }
        },
        "WORKFLOW_SCHEMA": workflow_schema,
        "WORKFLOW_TOOL_SCHEMA": workflow_tool_schema,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_session_status(
    owner: &str,
    device: &str,
    profile: &str,
    site: &str,
    permitted: bool,
    has_client: bool,
    healthy: bool,
    missing_capabilities: &[String],
    now: f64,
) -> Value {
    let status = if !permitted {
        "blocked"
    } else if !has_client {
        "unavailable"
    } else if !healthy {
        "upgrade_required"
    } else {
        "ready"
    };
    let expires_at = ((now + 120.0) * 1000.0).round() / 1000.0;
    let reference = json!({
        "owner": owner,
        "device": device,
        "profile": profile,
        "site": site,
        "expires_at": expires_at,
    });
    let encoded = URL_SAFE.encode(
        serde_json::to_string(&reference)
            .unwrap_or_default()
            .as_bytes(),
    );
    let session_ref = if status == "ready" {
        Value::String(encoded)
    } else {
        Value::Null
    };
    let next_action = if status == "ready" {
        "Execute a declared read operation to verify access; cookie presence is not proof of login."
    } else {
        "Check browser connection, capabilities and site access policy."
    };
    json!({
        "status": status,
        "authentication": "unknown",
        "session_ref": session_ref,
        "next_action": next_action,
        "missing_capabilities": missing_capabilities,
    })
}

pub fn decode_session_ref(reference_b64: &str) -> Result<Value, BrowserError> {
    let raw = URL_SAFE
        .decode(reference_b64.as_bytes())
        .map_err(|_| BrowserError::adapter_validation("Invalid session routing reference"))?;
    let text = String::from_utf8(raw)
        .map_err(|_| BrowserError::adapter_validation("Invalid session routing reference"))?;
    serde_json::from_str::<Value>(&text)
        .map_err(|_| BrowserError::adapter_validation("Invalid session routing reference"))
}

pub fn verify_session_match(
    reference: &Value,
    expected_ref_b64: Option<&str>,
    now: f64,
) -> Result<(), BrowserError> {
    let stale = || {
        BrowserError::adapter_execution(
            "session_stale",
            "Session routing reference expired or changed; request status again",
            false,
            None,
        )
    };
    let Some(exp_b64) = expected_ref_b64 else {
        return Err(stale());
    };
    let expected = decode_session_ref(exp_b64).map_err(|_| stale())?;
    let exp_at = reference
        .get("expires_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if !(now < exp_at && exp_at <= now + 121.0) {
        return Err(stale());
    }
    for key in ["owner", "device", "profile", "site"] {
        if reference.get(key) != expected.get(key) {
            return Err(stale());
        }
    }
    Ok(())
}

pub fn validate_site_tool_args(args: &Value) -> Result<(), BrowserError> {
    let site = val_to_str(args.get("site")).trim().to_owned();
    let operation = val_to_str(args.get("operation")).trim().to_owned();
    let has_truthy = |k: &str| match args.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        _ => true,
    };
    if site.is_empty()
        && (!operation.is_empty()
            || has_truthy("params")
            || has_truthy("action")
            || has_truthy("workflow")
            || has_truthy("session_ref"))
    {
        return Err(BrowserError::adapter_validation(
            "site is required for an operation or params",
        ));
    }
    if has_truthy("params") && operation.is_empty() {
        return Err(BrowserError::adapter_validation(
            "operation is required with params",
        ));
    }
    Ok(())
}

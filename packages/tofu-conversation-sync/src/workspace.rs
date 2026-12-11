//! Conversation application workspace policy, ported from
//! `packages/tofu-conversation-sync/src`.

use std::path::Path;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const WORKSPACE_CONFIG_KEY: &str = "_conversationWorkspace";

/// Compute the deterministic managed workspace path string under `runtime_base`.
pub fn workspace_path(
    runtime_base: &str,
    conversation_id: &str,
    owner_user_id: i64,
) -> Result<String, (String, String)> {
    if conversation_id.is_empty() || conversation_id.chars().count() > 256 {
        return Err((
            "conversationId".to_owned(),
            "A bounded conversation identity is required for a workspace".to_owned(),
        ));
    }
    let digest = format!("{:x}", Sha256::digest(conversation_id.as_bytes()));
    let path = Path::new(runtime_base)
        .join("data")
        .join("conversation_workspaces")
        .join(format!("u{owner_user_id}"))
        .join(digest);
    Ok(path.to_string_lossy().into_owned())
}

pub fn is_conversation_workspace(
    candidate_path: Option<&str>,
    runtime_base: &str,
    conversation_id: &str,
    owner_user_id: i64,
) -> bool {
    let Some(cand) = candidate_path.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(expected) = workspace_path(runtime_base, conversation_id, owner_user_id) else {
        return false;
    };
    Path::new(cand) == Path::new(&expected)
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Resolve workspace config policy given `chat_mode_active` and `runtime_base`.
/// Returns either a resolved config object (possibly needing `owner` if managed)
/// or an explicit `(field, message)` BadRequest error.
pub fn resolve_workspace_config(
    config: &Map<String, Value>,
    conversation_id: &str,
    owner_user_id: Option<i64>,
    runtime_base: &str,
    chat_mode_active: bool,
) -> Result<Value, (Option<String>, String)> {
    let mut result = config.clone();
    let has_caller_tools = result
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !chat_mode_active
        || is_truthy(result.get("project_remote"))
        || has_caller_tools
        || is_truthy(result.get("_explicitToolSchemas"))
        || result.contains_key("_projectDispatchAdmission")
    {
        return Ok(json!({"status": "resolved", "config": Value::Object(result)}));
    }

    let raw_path = result.get("projectPath");
    let mut path = match raw_path {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        _ => {
            return Err((
                Some("config.projectPath".to_owned()),
                "projectPath must be a string".to_owned(),
            ));
        }
    };

    let parse_root_list = |key: &str| -> Result<Vec<String>, (Option<String>, String)> {
        match result.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                        return Err((
                            None,
                            "Workspace root lists must contain nonempty paths".to_owned(),
                        ));
                    };
                    out.push(s.to_owned());
                }
                Ok(out)
            }
            _ => Err((
                None,
                "Workspace root lists must contain nonempty paths".to_owned(),
            )),
        }
    };
    let extras = parse_root_list("projectPaths")?;
    let readonly = parse_root_list("readOnlyPaths")?;

    if path.is_empty() && !extras.is_empty() {
        path = extras[0].clone();
        result.insert("projectPath".to_owned(), Value::String(path.clone()));
    }
    if path.is_empty() && !readonly.is_empty() {
        return Err((
            Some("config.readOnlyPaths".to_owned()),
            "Read-only roots require an explicit workspace selection".to_owned(),
        ));
    }
    if !path.is_empty() {
        return Ok(json!({"status": "resolved", "config": Value::Object(result)}));
    }
    let Some(owner) = owner_user_id else {
        return Ok(json!({"status": "needs_owner"}));
    };
    let managed = workspace_path(runtime_base, conversation_id, owner)
        .map_err(|(field, msg)| (Some(field), msg))?;
    result.insert("projectPath".to_owned(), Value::String(managed.clone()));
    result.insert("projectPaths".to_owned(), json!([managed]));
    result.insert("readOnlyPaths".to_owned(), json!([]));
    result.insert(
        WORKSPACE_CONFIG_KEY.to_owned(),
        json!({
            "version": 1,
            "kind": "managed",
            "ownerUserId": owner,
            "conversationId": conversation_id,
            "path": managed,
        }),
    );
    Ok(json!({"status": "resolved", "config": Value::Object(result)}))
}

/// Verify a task's managed workspace binding before directory creation.
pub fn verify_workspace_binding(
    config: &Map<String, Value>,
    runtime_base: &str,
    conversation_id: &str,
    owner_user_id: i64,
    aborted: bool,
) -> Result<String, (String, String)> {
    let path = workspace_path(runtime_base, conversation_id, owner_user_id)
        .map_err(|(f, m)| (format!("bad_request:{f}"), m))?;
    let expected = json!({
        "version": 1,
        "kind": "managed",
        "ownerUserId": owner_user_id,
        "conversationId": conversation_id,
        "path": path,
    });
    let binding_ok = config.get(WORKSPACE_CONFIG_KEY) == Some(&expected);
    let project_path_ok = config.get("projectPath").and_then(Value::as_str) == Some(path.as_str());
    let project_paths_ok = config.get("projectPaths") == Some(&json!([path]));
    let readonly_ok = matches!(
        config.get("readOnlyPaths"),
        None | Some(Value::Null) | Some(Value::Array(_))
    ) && config
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if !binding_ok || !project_path_ok || !project_paths_ok || !readonly_ok {
        return Err((
            "permission".to_owned(),
            "Managed workspace does not match its accepted owner and roots".to_owned(),
        ));
    }
    if aborted {
        return Err((
            "permission".to_owned(),
            "Task cancelled before workspace admission".to_owned(),
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_workspace_resolves_and_verifies() {
        let cfg = Map::new();
        let res = resolve_workspace_config(&cfg, "conv-1", Some(7), "/var/tofu", true).unwrap();
        assert_eq!(res["status"], "resolved");
        let resolved = res["config"].as_object().unwrap();
        let p = resolved["projectPath"].as_str().unwrap();
        assert!(is_conversation_workspace(Some(p), "/var/tofu", "conv-1", 7));
        let verified = verify_workspace_binding(resolved, "/var/tofu", "conv-1", 7, false).unwrap();
        assert_eq!(verified, p);
    }
}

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
    if owner_user_id < 1 {
        return Err((
            "ownerUserId".to_owned(),
            "A positive owner identity is required for a workspace".to_owned(),
        ));
    }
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
    tofu_contracts::py_compat::py_truthy_opt(v)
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

    #[test]
    fn workspace_path_enforces_identity_bounds_and_hashes_traversal_safely() {
        assert_eq!(
            workspace_path("/var/tofu", "conv-1", 0),
            Err((
                "ownerUserId".to_owned(),
                "A positive owner identity is required for a workspace".to_owned(),
            ))
        );
        assert_eq!(
            workspace_path("/var/tofu", "conv-1", -5),
            Err((
                "ownerUserId".to_owned(),
                "A positive owner identity is required for a workspace".to_owned(),
            ))
        );
        assert!(!is_conversation_workspace(
            Some("/var/tofu/data/conversation_workspaces/u0/deadbeef"),
            "/var/tofu",
            "conv-1",
            0
        ));
        assert!(
            resolve_workspace_config(&Map::new(), "conv-1", Some(0), "/var/tofu", true).is_err()
        );
        assert_eq!(
            workspace_path("/var/tofu", "", 7),
            Err((
                "conversationId".to_owned(),
                "A bounded conversation identity is required for a workspace".to_owned(),
            ))
        );
        assert_eq!(
            workspace_path("/var/tofu", &"x".repeat(257), 7),
            Err((
                "conversationId".to_owned(),
                "A bounded conversation identity is required for a workspace".to_owned(),
            ))
        );
        // Path traversal characters in conversation_id are SHA-256 hashed so the
        // resulting path stays strictly inside data/conversation_workspaces/u<id>/<64-hex>.
        let traversal = workspace_path("/var/tofu", "../../etc/passwd", 7).unwrap();
        assert!(traversal.starts_with("/var/tofu/data/conversation_workspaces/u7/"));
        assert!(!traversal.contains(".."));
        assert!(!traversal.contains("passwd"));
        let leaf = Path::new(&traversal).file_name().unwrap().to_str().unwrap();
        assert_eq!(leaf.len(), 64);
        assert!(leaf.bytes().all(|b| b.is_ascii_hexdigit()));

        // Different owners or conversations never collide.
        let p_u7 = workspace_path("/var/tofu", "conv-1", 7).unwrap();
        let p_u8 = workspace_path("/var/tofu", "conv-1", 8).unwrap();
        let p_c2 = workspace_path("/var/tofu", "conv-2", 7).unwrap();
        assert_ne!(p_u7, p_u8);
        assert_ne!(p_u7, p_c2);

        // is_conversation_workspace rejects None, empty, traversal suffixes, foreign owners/convs.
        assert!(!is_conversation_workspace(None, "/var/tofu", "conv-1", 7));
        assert!(!is_conversation_workspace(
            Some(""),
            "/var/tofu",
            "conv-1",
            7
        ));
        assert!(!is_conversation_workspace(
            Some(&p_u7),
            "/var/tofu",
            "conv-1",
            8
        ));
        assert!(!is_conversation_workspace(
            Some(&p_u7),
            "/var/tofu",
            "conv-2",
            7
        ));
        assert!(!is_conversation_workspace(
            Some(&format!("{p_u7}/../escape")),
            "/var/tofu",
            "conv-1",
            7
        ));
        assert!(!is_conversation_workspace(Some(&p_u7), "/var/tofu", "", 7));
    }

    #[test]
    fn resolve_workspace_config_covers_bypass_validation_and_needs_owner() {
        // Inactive chat mode, remote project, explicit tools, explicit schemas, or admission bypass resolution.
        for (chat_active, raw_cfg) in [
            (false, json!({})),
            (true, json!({"project_remote": true})),
            (true, json!({"tools": [{"name": "custom"}]})),
            (true, json!({"_explicitToolSchemas": true})),
            (true, json!({"_projectDispatchAdmission": {}})),
        ] {
            let map = raw_cfg.as_object().unwrap();
            let res =
                resolve_workspace_config(map, "conv-1", Some(7), "/var/tofu", chat_active).unwrap();
            assert_eq!(res["status"], "resolved");
            assert_eq!(res["config"], raw_cfg);
        }

        // Non-string projectPath (number/object/true) fails with exact field & message.
        for bad_path in [json!(123), json!(true), json!(["/tmp"])] {
            let cfg = json!({"projectPath": bad_path});
            assert_eq!(
                resolve_workspace_config(cfg.as_object().unwrap(), "c1", Some(7), "/base", true),
                Err((
                    Some("config.projectPath".to_owned()),
                    "projectPath must be a string".to_owned(),
                ))
            );
        }

        // Invalid projectPaths / readOnlyPaths lists fail closed.
        for bad_cfg in [
            json!({"projectPaths": "not-an-array"}),
            json!({"projectPaths": [""]}),
            json!({"projectPaths": [123]}),
            json!({"readOnlyPaths": [""]}),
            json!({"readOnlyPaths": {"a": 1}}),
        ] {
            assert_eq!(
                resolve_workspace_config(
                    bad_cfg.as_object().unwrap(),
                    "c1",
                    Some(7),
                    "/base",
                    true
                ),
                Err((
                    None,
                    "Workspace root lists must contain nonempty paths".to_owned(),
                ))
            );
        }

        // readOnlyPaths without any explicit workspace root is refused.
        let ro_only = json!({"readOnlyPaths": ["/readonly"]});
        assert_eq!(
            resolve_workspace_config(ro_only.as_object().unwrap(), "c1", Some(7), "/base", true),
            Err((
                Some("config.readOnlyPaths".to_owned()),
                "Read-only roots require an explicit workspace selection".to_owned(),
            ))
        );

        // projectPaths[0] promotes to projectPath when projectPath is omitted/false.
        let promoted = json!({"projectPath": false, "projectPaths": ["/repo/a", "/repo/b"]});
        let res =
            resolve_workspace_config(promoted.as_object().unwrap(), "c1", Some(7), "/base", true)
                .unwrap();
        assert_eq!(res["status"], "resolved");
        assert_eq!(res["config"]["projectPath"], "/repo/a");
        assert!(res["config"].get(WORKSPACE_CONFIG_KEY).is_none());

        // No explicit path and no owner_user_id signals needs_owner.
        let empty = Map::new();
        assert_eq!(
            resolve_workspace_config(&empty, "c1", None, "/base", true).unwrap(),
            json!({"status": "needs_owner"})
        );

        // Empty conversation_id when synthesizing managed workspace fails with field error.
        assert_eq!(
            resolve_workspace_config(&empty, "", Some(7), "/base", true),
            Err((
                Some("conversationId".to_owned()),
                "A bounded conversation identity is required for a workspace".to_owned(),
            ))
        );
    }

    #[test]
    fn verify_workspace_binding_rejects_foreign_owner_traversal_and_abort() {
        let res =
            resolve_workspace_config(&Map::new(), "conv-1", Some(7), "/var/tofu", true).unwrap();
        let valid = res["config"].as_object().unwrap().clone();
        let perm_err = Err((
            "permission".to_owned(),
            "Managed workspace does not match its accepted owner and roots".to_owned(),
        ));

        // Foreign owner or foreign conversation is rejected.
        assert_eq!(
            verify_workspace_binding(&valid, "/var/tofu", "conv-1", 8, false),
            perm_err
        );
        assert_eq!(
            verify_workspace_binding(&valid, "/var/tofu", "conv-other", 7, false),
            perm_err
        );

        // Tampered projectPath (including traversal), extra projectPaths, injected readOnlyPaths,
        // or tampered binding metadata all fail with permission error.
        let mut tampered_path = valid.clone();
        tampered_path.insert("projectPath".to_owned(), json!("/var/tofu/../../etc"));
        assert_eq!(
            verify_workspace_binding(&tampered_path, "/var/tofu", "conv-1", 7, false),
            perm_err
        );

        let mut extra_root = valid.clone();
        extra_root.insert(
            "projectPaths".to_owned(),
            json!([valid["projectPath"], "/etc"]),
        );
        assert_eq!(
            verify_workspace_binding(&extra_root, "/var/tofu", "conv-1", 7, false),
            perm_err
        );

        let mut injected_ro = valid.clone();
        injected_ro.insert("readOnlyPaths".to_owned(), json!(["/etc"]));
        assert_eq!(
            verify_workspace_binding(&injected_ro, "/var/tofu", "conv-1", 7, false),
            perm_err
        );

        let mut bad_meta = valid.clone();
        bad_meta[WORKSPACE_CONFIG_KEY]["version"] = json!(2);
        assert_eq!(
            verify_workspace_binding(&bad_meta, "/var/tofu", "conv-1", 7, false),
            perm_err
        );

        // Aborted task fails with cancellation error even when binding is valid.
        assert_eq!(
            verify_workspace_binding(&valid, "/var/tofu", "conv-1", 7, true),
            Err((
                "permission".to_owned(),
                "Task cancelled before workspace admission".to_owned(),
            ))
        );

        // Empty conversation_id fails with bad_request prefix.
        assert_eq!(
            verify_workspace_binding(&valid, "/var/tofu", "", 7, false),
            Err((
                "bad_request:conversationId".to_owned(),
                "A bounded conversation identity is required for a workspace".to_owned(),
            ))
        );
    }
}

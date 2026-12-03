//! Owner off-limits Hope queues and the run_command CLI guard policy.
//!
//! Mirrors `lib/tools/hope_queue_policy.py`. The JSON file named by
//! `TOFU_HOPE_QUEUE_POLICY` is read by the Python transport; this owner
//! validates the document, extracts queue candidates from `.hope` text, scopes
//! entries to a project, and renders the typed refusal. Missing or malformed
//! policy state falls back to exactly the v1 `m17` entry by the caller.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{ToolsError, ToolsResult};

pub const POLICY_ENV: &str = "TOFU_HOPE_QUEUE_POLICY";
pub const POLICY_FILENAME: &str = "HOPE_QUEUE_POLICY.json";
pub const CAPABILITY: &str = "tofu/queue-policy";
pub const PROJECT_META: &str = "tofu/project";
pub const BYTE_LIMIT: usize = 65536;

const REQUIRED: [&str; 4] = ["id", "queue", "since", "reason"];
const ENTRY_KEYS: [&str; 5] = ["id", "projects", "queue", "reason", "since"];
const QUEUE_KEYS: [&str; 2] = ["queue", "afo.app.queue"];

pub fn default_entries() -> Value {
    json!([{
        "id": "m17",
        "queue": "root.hldy_training_cluster.your-user.h910c_m17_public",
        "since": "2026-11-13T11:01+08:00",
        "reason": "queue admin 杨睿 asked for release; owner decision",
    }])
}

fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").expect("valid regex"))
}

fn queue_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.-]{1,256}$").expect("valid regex"))
}

fn conf_pair_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([^=:]+?)\s*[=:]\s*(.*)$").expect("valid regex"))
}

fn invalid(message: impl Into<String>) -> ToolsError {
    ToolsError::value_error(message.into())
}

/// Validate the Router's policy document, returning its ordered entries.
pub fn validate_document(document: &Value) -> ToolsResult<Vec<Value>> {
    let Some(object) = document.as_object() else {
        return Err(invalid("top level must hold only version and off_limits"));
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "$schema" | "version" | "off_limits"))
    {
        return Err(invalid("top level must hold only version and off_limits"));
    }
    if object.get("version").and_then(Value::as_i64) != Some(1)
        || object.get("version").is_some_and(Value::is_boolean)
    {
        return Err(invalid("version must be 1"));
    }
    let Some(entries) = object.get("off_limits").and_then(Value::as_array) else {
        return Err(invalid("off_limits must be a list"));
    };
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let where_ = format!("off_limits[{index}]");
        let Some(entry_obj) = entry.as_object() else {
            return Err(invalid(format!(
                "{where_} must hold only ['id', 'projects', 'queue', 'reason', 'since']"
            )));
        };
        if entry_obj
            .keys()
            .any(|key| !ENTRY_KEYS.contains(&key.as_str()))
        {
            return Err(invalid(format!(
                "{where_} must hold only ['id', 'projects', 'queue', 'reason', 'since']"
            )));
        }
        let Some(id) = entry_obj.get("id").and_then(Value::as_str) else {
            return Err(invalid(format!("{where_}.id is missing or malformed")));
        };
        if !id_re().is_match(id) {
            return Err(invalid(format!("{where_}.id is missing or malformed")));
        }
        if seen.iter().any(|existing| existing == id) {
            return Err(invalid(format!("{where_}.id repeats")));
        }
        seen.push(id.to_string());
        let Some(queue) = entry_obj.get("queue").and_then(Value::as_str) else {
            return Err(invalid(format!(
                "{where_}.queue is missing or malformed"
            )));
        };
        if !queue_re().is_match(queue) {
            return Err(invalid(format!(
                "{where_}.queue is missing or malformed"
            )));
        }
        for key in ["since", "reason"] {
            let valid = entry_obj
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty());
            if !valid {
                return Err(invalid(format!("{where_}.{key} is required")));
            }
        }
        if let Some(projects) = entry_obj.get("projects").filter(|v| !v.is_null()) {
            let Some(items) = projects.as_array() else {
                return Err(invalid(format!(
                    "{where_}.projects must be a non-empty list of distinct absolute paths"
                )));
            };
            let mut distinct: Vec<&str> = Vec::new();
            for item in items {
                let Some(path) = item.as_str() else {
                    return Err(invalid(format!(
                        "{where_}.projects must be a non-empty list of distinct absolute paths"
                    )));
                };
                if !path.starts_with('/') || path.contains('\0') {
                    return Err(invalid(format!(
                        "{where_}.projects must be a non-empty list of distinct absolute paths"
                    )));
                }
                if distinct.contains(&path) {
                    return Err(invalid(format!(
                        "{where_}.projects must be a non-empty list of distinct absolute paths"
                    )));
                }
                distinct.push(path);
            }
            if distinct.is_empty() {
                return Err(invalid(format!(
                    "{where_}.projects must be a non-empty list of distinct absolute paths"
                )));
            }
        }
        out.push(entry.clone());
    }
    let _ = REQUIRED;
    Ok(out)
}

/// Extract queue candidates from one `.hope` body.
pub fn queues_in_conf(text: &Value) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let Some(text) = text.as_str() else {
        return found;
    };
    for line in text.split('\n') {
        let stripped = line.trim();
        if stripped.is_empty() || matches!(stripped.as_bytes().first(), Some(b'#' | b';' | b'[')) {
            continue;
        }
        let Some(captures) = conf_pair_re().captures(stripped) else {
            continue;
        };
        let key = captures[1].trim().to_lowercase();
        if !QUEUE_KEYS.contains(&key.as_str()) {
            continue;
        }
        let value = captures[2]
            .trim()
            .trim_matches(|c| c == '\'' || c == '"')
            .trim();
        if !value.is_empty() && !found.iter().any(|existing| existing == value) {
            found.push(value.to_string());
        }
    }
    found
}

fn same_queue(listed: &str, queue: &str) -> bool {
    if listed == queue {
        return true;
    }
    if !listed.contains('.') || !queue.contains('.') {
        return listed.rsplit('.').next() == queue.rsplit('.').next();
    }
    false
}

/// Filter policy entries by canonical project identity.
///
/// `canonical_projects` is aligned with `entries`: `null` means the entry has
/// no project scope, otherwise the transport's canonical paths for that entry.
pub fn applicable_entries(
    entries: &[Value],
    project: Option<&str>,
    canonical_project: Option<&str>,
    canonical_projects: &[Value],
) -> Vec<Value> {
    if project.is_none_or(str::is_empty) {
        return entries.to_vec();
    }
    entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            let Some(projects) = entry.get("projects").filter(|v| !v.is_null()) else {
                return true;
            };
            if projects.as_array().is_none_or(Vec::is_empty) {
                return true;
            }
            canonical_projects
                .get(*index)
                .and_then(Value::as_array)
                .is_some_and(|listed| {
                    let caller = canonical_project.unwrap_or("");
                    listed
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|path| path == caller)
                })
        })
        .map(|(_, entry)| entry.clone())
        .collect()
}

fn refusal_base(path: &str, source: &str, code: &str, error: String) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(false));
    out.insert("error_code".into(), Value::String(code.into()));
    out.insert("stage".into(), Value::String("queue_policy".into()));
    out.insert("error".into(), Value::String(error));
    out.insert("policy_path".into(), Value::String(path.into()));
    out.insert("policy_source".into(), Value::String(source.into()));
    out.insert("submitted".into(), Value::Bool(false));
    out.insert("retryable".into(), Value::Bool(false));
    out.insert("safe_to_retry".into(), Value::Bool(false));
    out
}

/// Return a typed refusal, or `null` when the request may proceed.
pub fn refusal(
    applicable: &[Value],
    queues: &[Value],
    conf_unknown: bool,
    policy_path: &str,
    policy_source: &str,
    policy_described: &str,
) -> Value {
    for raw in queues {
        let queue = raw
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| raw.to_string());
        let queue = queue
            .trim()
            .trim_matches(|c| c == '\'' || c == '"')
            .trim();
        if queue.is_empty() {
            continue;
        }
        for entry in applicable {
            let Some(entry_obj) = entry.as_object() else {
                continue;
            };
            let Some(listed) = entry_obj.get("queue").and_then(Value::as_str) else {
                continue;
            };
            if !same_queue(listed, queue) {
                continue;
            }
            let id = entry_obj.get("id").and_then(Value::as_str).unwrap_or("");
            let reason = entry_obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let since = entry_obj
                .get("since")
                .and_then(Value::as_str)
                .unwrap_or("");
            let error = format!(
                "Queue {queue} is off-limits by entry '{id}' of the {policy_described}: \
{reason} (since {since}). No job was submitted; choose another queue in the .hope config."
            );
            let mut out =
                refusal_base(policy_path, policy_source, "queue_off_limits", error);
            out.insert("queue".into(), Value::String(queue.to_string()));
            let mut policy_entry = Map::new();
            for key in ["id", "queue", "projects", "since", "reason"] {
                if let Some(value) = entry_obj.get(key) {
                    policy_entry.insert(key.into(), value.clone());
                }
            }
            out.insert("policy_entry".into(), Value::Object(policy_entry));
            return Value::Object(out);
        }
    }
    if conf_unknown && !applicable.is_empty() {
        let ids = applicable
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let error = format!(
            "This submission does not carry its .hope body, so its queue cannot be checked \
against entries {ids} of the {policy_described}. No job was submitted; submit with the .hope body \
(submit_job, or a rerun/clone with hopeConf)."
        );
        return Value::Object(refusal_base(
            policy_path,
            policy_source,
            "queue_policy_unresolved",
            error,
        ));
    }
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Value {
        json!({
            "id": "m17",
            "queue": "root.hldy_training_cluster.your-user.h910c_m17_public",
            "since": "2026-11-13T11:01+08:00",
            "reason": "queue admin asked for release",
        })
    }

    #[test]
    fn default_document_validates_and_keeps_m17() {
        let entries = validate_document(&json!({"version": 1, "off_limits": [entry()]}))
            .expect("valid policy");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "m17");
        assert_eq!(default_entries()[0]["id"], "m17");
    }

    #[test]
    fn rejects_unknown_fields_duplicates_and_bad_projects() {
        assert!(validate_document(&json!({"version": 1, "off_limits": [], "x": 1})).is_err());
        assert!(validate_document(&json!({"version": true, "off_limits": []})).is_err());
        assert!(
            validate_document(&json!({"version": 1, "off_limits": [entry(), entry()]})).is_err()
        );
        assert!(validate_document(&json!({
            "version": 1,
            "off_limits": [{"id": "m17", "queue": "q", "since": "s", "reason": "r",
                            "projects": ["relative"]}]
        }))
        .is_err());
    }

    #[test]
    fn parses_conf_body_and_ignores_comments() {
        let queues = queues_in_conf(&json!(
            "[resource]\nqueue = root.x\nafo.app.queue=root.y\n# queue=z\nqueue='root.w'\n"
        ));
        assert_eq!(queues, vec!["root.x", "root.y", "root.w"]);
    }

    #[test]
    fn refuses_exact_entry_and_renders_unresolved() {
        let out = refusal(
            &[entry()],
            &[json!("h910c_m17_public")],
            false,
            "/policy",
            "file",
            "owner policy /policy",
        );
        assert_eq!(out["ok"], false);
        assert_eq!(out["error_code"], "queue_off_limits");
        assert_eq!(out["policy_entry"]["id"], "m17");
        assert!(out["error"].as_str().unwrap().contains("/policy"));
        let unresolved = refusal(
            &[entry()],
            &[],
            true,
            "/policy",
            "built-in default",
            "built-in default (owner policy /policy is missing)",
        );
        assert_eq!(unresolved["error_code"], "queue_policy_unresolved");
        assert!(refusal(&[entry()], &[json!("root.x")], false, "/p", "file", "owner policy /p")
            .is_null());
    }

    #[test]
    fn scopes_entries_to_canonical_project() {
        let scoped = json!({
            "id": "m17", "queue": "q", "since": "s", "reason": "r",
            "projects": ["/path/to/project"]
        });
        let entries = vec![scoped];
        let canonical = json!(["/canonical/project"]);
        assert_eq!(
            applicable_entries(&entries, Some("/worktree"), Some("/canonical/project"), &[canonical.clone()]).len(),
            1
        );
        assert!(applicable_entries(
            &entries,
            Some("/worktree"),
            Some("/other"),
            &[canonical]
        )
        .is_empty());
        assert_eq!(
            applicable_entries(&entries, None, None, &[json!(null)]).len(),
            1
        );
    }
}

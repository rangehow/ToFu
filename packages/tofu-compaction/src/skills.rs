//! Active skill message protection (`_skills.py`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::common::{char_prefix, py_is_truthy};

/// Returns sorted indices of messages protected because they belong to the
/// latest active `load_skill` receipt for each skill id.
pub fn active_skill_message_indices(messages: &[Value], task: Option<&Value>) -> Vec<usize> {
    let Some(task_obj) = task.and_then(Value::as_object) else {
        return Vec::new();
    };
    let has_skill_msg = messages.iter().any(|m| {
        m.as_object().is_some_and(|o| {
            o.get("role").and_then(Value::as_str) == Some("tool")
                && o.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.starts_with("Skill loaded:"))
        })
    });
    if !has_skill_msg {
        return Vec::new();
    }

    let mut latest: HashMap<String, (Value, String)> = HashMap::new();
    for field in ["_checkpointToolRounds", "toolRounds"] {
        if let Some(rows) = task_obj.get(field).and_then(Value::as_array) {
            for row in rows {
                let Some(robj) = row.as_object() else {
                    continue;
                };
                if robj.get("toolName").and_then(Value::as_str) != Some("load_skill") {
                    continue;
                }
                let Some(content) = robj.get("toolContent").and_then(Value::as_str) else {
                    continue;
                };
                if !content.starts_with("Skill loaded:") {
                    continue;
                }
                let head = char_prefix(content, 1024);
                let mut skill_id = String::new();
                for line in head.lines().take(8) {
                    if let Some(rest) = line.strip_prefix("id: ") {
                        skill_id = rest.trim().to_owned();
                        break;
                    }
                }
                if !skill_id.is_empty() {
                    if let Some(tc_id) = robj.get("toolCallId") {
                        if py_is_truthy(tc_id) {
                            latest.insert(skill_id, (tc_id.clone(), content.to_owned()));
                        }
                    }
                }
            }
        }
    }
    if latest.is_empty() {
        return Vec::new();
    }
    let wanted: Vec<(Value, String)> = latest.into_values().collect();
    let mut protected: HashSet<usize> = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let Some(mobj) = message.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant")
            || !mobj.get("tool_calls").is_some_and(py_is_truthy)
        {
            continue;
        }
        let mut end = index + 1;
        while end < messages.len()
            && messages[end]
                .as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        {
            end += 1;
        }
        let matched = messages[index + 1..end].iter().any(|res| {
            let Some(robj) = res.as_object() else {
                return false;
            };
            let Some(c) = robj.get("content").and_then(Value::as_str) else {
                return false;
            };
            let tcid = robj.get("tool_call_id").unwrap_or(&Value::Null);
            wanted.iter().any(|(w_id, w_c)| w_id == tcid && w_c == c)
        });
        if matched {
            for pos in index..end {
                protected.insert(pos);
            }
        }
    }
    let mut out: Vec<usize> = protected.into_iter().collect();
    out.sort_unstable();
    out
}

//! Cross-day TODO normalization, fuzzy matching, manual-state preservation,
//! carryover extraction, and yesterday write-back logic.

use crate::error::{StudioError, StudioResult};
use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub(crate) fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Normalize TODO text matching Python `re.sub(r'[\s\W]+', '', text.strip().lower())`.
pub fn normalize_todo_text(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter(|&c| c.is_alphanumeric() || c == '_')
        .collect()
}

/// Multi-signal fuzzy TODO matcher (exact, substring len>3, char-set Jaccard, char LCS DP).
pub fn fuzzy_todo_match(text_a: &str, text_b: &str, threshold: f64) -> bool {
    let norm_a = normalize_todo_text(text_a);
    let norm_b = normalize_todo_text(text_b);
    let chars_a: Vec<char> = norm_a.chars().collect();
    let chars_b: Vec<char> = norm_b.chars().collect();
    if chars_a.is_empty() || chars_b.is_empty() {
        return false;
    }
    if norm_a == norm_b {
        return true;
    }
    if chars_a.len() > 3
        && chars_b.len() > 3
        && (norm_a.contains(&norm_b) || norm_b.contains(&norm_a))
    {
        return true;
    }
    let set_a: HashSet<char> = chars_a.iter().copied().collect();
    let set_b: HashSet<char> = chars_b.iter().copied().collect();
    let union_len = set_a.union(&set_b).count();
    let char_jaccard = if union_len > 0 {
        set_a.intersection(&set_b).count() as f64 / union_len as f64
    } else {
        0.0
    };
    if char_jaccard >= threshold {
        return true;
    }
    let m = chars_a.len();
    let n = chars_b.len();
    let mut prev = vec![0usize; n + 1];
    let mut cur = vec![0usize; n + 1];
    for i in 1..=m {
        cur[0] = 0;
        let ca = chars_a[i - 1];
        for j in 1..=n {
            if ca == chars_b[j - 1] {
                cur[j] = prev[j - 1] + 1;
            } else {
                cur[j] = prev[j].max(cur[j - 1]);
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let lcs_ratio = prev[n] as f64 / m.max(n) as f64;
    lcs_ratio >= threshold
}

/// Strict TODO identity for manual-state preservation: normalized equality or containment (len>3).
pub fn same_todo(a: &str, b: &str) -> bool {
    let na = normalize_todo_text(a);
    let nb = normalize_todo_text(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    let la = na.chars().count();
    let lb = nb.chars().count();
    la > 3 && lb > 3 && (na.contains(&nb) || nb.contains(&na))
}

/// Preserve user manual edits across report regeneration (all 4 rules).
pub fn merge_manual_state(result: &mut Value, existing: &Value) {
    let Some(existing_obj) = existing.as_object() else {
        return;
    };
    if existing_obj.is_empty() {
        return;
    }
    let Some(result_obj) = result.as_object_mut() else {
        return;
    };

    // 1) Manual stream status overrides (conv_ids overlap first, else normalized title).
    let manual_streams: Vec<&Map<String, Value>> = existing_obj
        .get("streams")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|s| is_truthy(s.get("_manual")))
                .collect()
        })
        .unwrap_or_default();

    if !manual_streams.is_empty() {
        if let Some(Value::Array(streams)) = result_obj.get_mut("streams") {
            for new_val in streams.iter_mut() {
                let Some(new_s) = new_val.as_object_mut() else {
                    continue;
                };
                let new_ids: Vec<Value> = new_s
                    .get("conv_ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let new_title_n =
                    normalize_todo_text(new_s.get("title").and_then(Value::as_str).unwrap_or(""));
                for old_s in &manual_streams {
                    let old_ids: &[Value] = old_s
                        .get("conv_ids")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let old_title_n = normalize_todo_text(
                        old_s.get("title").and_then(Value::as_str).unwrap_or(""),
                    );
                    let matched = if !new_ids.is_empty() && !old_ids.is_empty() {
                        new_ids.iter().any(|x| old_ids.contains(x))
                    } else if !new_title_n.is_empty() && !old_title_n.is_empty() {
                        new_title_n == old_title_n
                    } else {
                        false
                    };
                    if matched {
                        let status = match old_s.get("status") {
                            Some(st) => st.clone(),
                            None => new_s.get("status").cloned().unwrap_or(Value::Null),
                        };
                        let is_done = status.as_str() == Some("done");
                        new_s.insert("status".into(), status);
                        new_s.insert("_manual".into(), Value::Bool(true));
                        if is_done {
                            new_s.insert("remaining".into(), Value::Null);
                        }
                        break;
                    }
                }
            }
        }
    }

    let old_tomorrow: Vec<&Map<String, Value>> = existing_obj
        .get("tomorrow")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    let new_tomorrow_val = result_obj
        .entry("tomorrow".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));

    if let Value::Array(new_tomorrow) = new_tomorrow_val {
        // 2) Carry done-state onto matching new TODO items.
        let done_texts: Vec<&str> = old_tomorrow
            .iter()
            .filter(|t| is_truthy(t.get("done")))
            .map(|t| t.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect();

        if !done_texts.is_empty() {
            for item in new_tomorrow.iter_mut() {
                let Some(obj) = item.as_object_mut() else {
                    continue;
                };
                let nt_text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                if done_texts.iter().any(|dt| same_todo(nt_text, dt)) {
                    obj.insert("done".into(), Value::Bool(true));
                }
            }
        }

        // 3) Re-append manually-added TODOs the fresh analysis didn't re-propose.
        let new_texts: Vec<String> = new_tomorrow
            .iter()
            .filter_map(Value::as_object)
            .map(|t| {
                t.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            })
            .collect();

        for old_t in &old_tomorrow {
            if !is_truthy(old_t.get("_manual")) {
                continue;
            }
            let ot_text = old_t.get("text").and_then(Value::as_str).unwrap_or("");
            if new_texts.iter().any(|nt| same_todo(ot_text, nt)) {
                continue;
            }
            new_tomorrow.push(Value::Object((*old_t).clone()));
        }
    }

    // 4) Legacy manual tasks[] (_todo).
    let manual_tasks: Vec<Value> = existing_obj
        .get("tasks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|t| is_truthy(t.get("_todo")))
                .map(|t| Value::Object(t.clone()))
                .collect()
        })
        .unwrap_or_default();

    if !manual_tasks.is_empty() {
        let tasks_val = result_obj
            .entry("tasks".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(tasks) = tasks_val {
            tasks.extend(manual_tasks);
        }
    }
}

/// Compute ISO date string for the day immediately before `target_date`.
pub fn prev_date_iso(target_date: &str) -> StudioResult<String> {
    let dt = NaiveDate::parse_from_str(target_date, "%Y-%m-%d").map_err(|_| {
        StudioError::value_error(format!("Invalid isoformat string: '{target_date}'"))
    })?;
    let prev = dt
        .pred_opt()
        .ok_or_else(|| StudioError::value_error("date out of range"))?;
    Ok(prev.format("%Y-%m-%d").to_string())
}

pub fn yesterday_carryover(prev: &Value) -> Vec<String> {
    let Some(obj) = prev.as_object() else {
        return Vec::new();
    };
    let mut items: Vec<String> = Vec::new();
    if let Some(Value::Array(tomorrow)) = obj.get("tomorrow") {
        for todo in tomorrow {
            let Some(t) = todo.as_object() else {
                continue;
            };
            if !is_truthy(t.get("done")) {
                if let Some(text) = t.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        items.push(text.to_owned());
                    }
                }
            }
        }
    }
    if let Some(Value::Array(streams)) = obj.get("streams") {
        for s in streams {
            let Some(so) = s.as_object() else {
                continue;
            };
            if matches!(
                so.get("status").and_then(Value::as_str),
                Some("in_progress" | "blocked")
            ) {
                let title = so.get("title").and_then(Value::as_str).unwrap_or("");
                items.push(title.to_owned());
            }
        }
    }
    items.into_iter().filter(|x| !x.trim().is_empty()).collect()
}

pub fn today_inherited_todos(prev: &Value, yesterday: &str) -> Vec<Value> {
    let Some(obj) = prev.as_object() else {
        return Vec::new();
    };
    let mut items = Vec::new();
    if let Some(Value::Array(tomorrow)) = obj.get("tomorrow") {
        for todo in tomorrow {
            let Some(t) = todo.as_object() else {
                continue;
            };
            if !is_truthy(t.get("done")) {
                if let Some(text) = t.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        let mut item = Map::new();
                        item.insert(
                            "id".into(),
                            t.get("id")
                                .cloned()
                                .unwrap_or_else(|| Value::String(String::new())),
                        );
                        item.insert("text".into(), Value::String(text.to_owned()));
                        item.insert("done".into(), Value::Bool(false));
                        item.insert("_inherited".into(), Value::Bool(true));
                        item.insert("_origin_date".into(), Value::String(yesterday.to_owned()));
                        if is_truthy(t.get("quick_action")) {
                            if let Some(qa) = t.get("quick_action") {
                                item.insert("quick_action".into(), qa.clone());
                            }
                        }
                        items.push(Value::Object(item));
                    }
                }
            }
        }
    }
    items
}

pub fn yesterday_todo_accountability(prev: &Value) -> Vec<Value> {
    let Some(obj) = prev.as_object() else {
        return Vec::new();
    };
    let mut results = Vec::new();
    if let Some(Value::Array(tomorrow)) = obj.get("tomorrow") {
        for todo in tomorrow {
            let Some(t) = todo.as_object() else {
                continue;
            };
            if let Some(text) = t.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    results.push(json!([text, is_truthy(t.get("done"))]));
                }
            }
        }
    }
    results
}

pub fn mark_yesterday_todos_done(
    prev: &mut Value,
    yesterday_done: &[Value],
    stream_titles: &[Value],
) -> (usize, Vec<String>) {
    let all_done_texts: Vec<&str> = yesterday_done
        .iter()
        .chain(stream_titles.iter())
        .filter_map(Value::as_str)
        .collect();
    if all_done_texts.is_empty() {
        return (0, Vec::new());
    }
    let Some(obj) = prev.as_object_mut() else {
        return (0, Vec::new());
    };
    let mut changed = 0usize;
    let mut marked = Vec::new();
    if let Some(Value::Array(tomorrow)) = obj.get_mut("tomorrow") {
        for todo in tomorrow.iter_mut() {
            let Some(t) = todo.as_object_mut() else {
                continue;
            };
            if is_truthy(t.get("done")) && !is_truthy(t.get("_auto_closed")) {
                continue;
            }
            let todo_text = match t.get("text").and_then(Value::as_str) {
                Some(s) if !s.is_empty() => s.to_owned(),
                _ => continue,
            };
            if all_done_texts
                .iter()
                .any(|done_text| fuzzy_todo_match(&todo_text, done_text, 0.35))
            {
                t.insert("done".into(), Value::Bool(true));
                t.remove("_auto_closed");
                changed += 1;
                marked.push(todo_text);
            }
        }
    }
    (changed, marked)
}

pub fn close_yesterday_remaining_todos(prev: &mut Value, yesterday: &str) -> (Vec<Value>, usize) {
    let Some(obj) = prev.as_object_mut() else {
        return (Vec::new(), 0);
    };
    let mut unfinished = Vec::new();
    let mut changed = 0usize;
    if let Some(Value::Array(tomorrow)) = obj.get_mut("tomorrow") {
        for todo in tomorrow.iter_mut() {
            let Some(t) = todo.as_object_mut() else {
                continue;
            };
            let todo_text = match t.get("text").and_then(Value::as_str) {
                Some(s) if !s.is_empty() => s.to_owned(),
                _ => continue,
            };
            if is_truthy(t.get("done")) && !is_truthy(t.get("_auto_closed")) {
                continue;
            }
            if !is_truthy(t.get("done")) {
                t.insert("done".into(), Value::Bool(true));
                t.insert("_auto_closed".into(), Value::Bool(true));
                changed += 1;
            }
            let mut uf_item = Map::new();
            uf_item.insert("text".into(), Value::String(todo_text));
            uf_item.insert("_origin_date".into(), Value::String(yesterday.to_owned()));
            if is_truthy(t.get("quick_action")) {
                if let Some(qa) = t.get("quick_action") {
                    uf_item.insert("quick_action".into(), qa.clone());
                }
            }
            unfinished.push(Value::Object(uf_item));
        }
    }
    (unfinished, changed)
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_normalize_todo_text(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(normalize_todo_text(text)))
}

pub fn op_fuzzy_todo_match(payload: &Value) -> StudioResult<Value> {
    let text_a = payload.get("text_a").and_then(Value::as_str).unwrap_or("");
    let text_b = payload.get("text_b").and_then(Value::as_str).unwrap_or("");
    let threshold = payload
        .get("threshold")
        .and_then(Value::as_f64)
        .unwrap_or(0.35);
    Ok(Value::Bool(fuzzy_todo_match(text_a, text_b, threshold)))
}

pub fn op_merge_manual_state(payload: &Value) -> StudioResult<Value> {
    let mut result = payload.get("result").cloned().unwrap_or(Value::Null);
    let existing = payload.get("existing").unwrap_or(&Value::Null);
    merge_manual_state(&mut result, existing);
    Ok(result)
}

pub fn op_prev_date_iso(payload: &Value) -> StudioResult<Value> {
    let target_date = payload
        .get("target_date")
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::type_error("fromisoformat: argument must be str"))?;
    Ok(Value::String(prev_date_iso(target_date)?))
}

pub fn op_yesterday_carryover(payload: &Value) -> StudioResult<Value> {
    let prev = payload.get("prev").unwrap_or(&Value::Null);
    Ok(json!(yesterday_carryover(prev)))
}

pub fn op_today_inherited_todos(payload: &Value) -> StudioResult<Value> {
    let prev = payload.get("prev").unwrap_or(&Value::Null);
    let yesterday = payload
        .get("yesterday")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Array(today_inherited_todos(prev, yesterday)))
}

pub fn op_yesterday_todo_accountability(payload: &Value) -> StudioResult<Value> {
    let prev = payload.get("prev").unwrap_or(&Value::Null);
    Ok(Value::Array(yesterday_todo_accountability(prev)))
}

pub fn op_mark_yesterday_todos_done(payload: &Value) -> StudioResult<Value> {
    let mut prev = payload.get("prev").cloned().unwrap_or(Value::Null);
    let yesterday_done = payload
        .get("yesterday_done")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let stream_titles = payload
        .get("stream_titles")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (changed, marked) = mark_yesterday_todos_done(&mut prev, yesterday_done, stream_titles);
    Ok(json!({
        "prev": prev,
        "changed": changed,
        "marked": marked,
    }))
}

pub fn op_close_yesterday_remaining_todos(payload: &Value) -> StudioResult<Value> {
    let mut prev = payload.get("prev").cloned().unwrap_or(Value::Null);
    let yesterday = payload
        .get("yesterday")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (unfinished, changed) = close_yesterday_remaining_todos(&mut prev, yesterday);
    Ok(json!({
        "unfinished": unfinished,
        "prev": prev,
        "changed": changed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_and_fuzzy_match() {
        assert_eq!(normalize_todo_text("  Fix the Bug!! "), "fixthebug");
        assert_eq!(normalize_todo_text("foo_bar-123"), "foo_bar123");
        assert!(fuzzy_todo_match("修复图片回显", "修复图片回显", 0.35));
        assert!(fuzzy_todo_match("修复图片回显", "修复图片回显问题", 0.35));
        assert!(!fuzzy_todo_match("write the parser", "buy groceries", 0.35));
        assert!(!fuzzy_todo_match("", "anything", 0.35));
    }

    #[test]
    fn test_merge_manual_state_all_rules() {
        let existing = json!({
            "streams": [
                {"id": "s-old", "title": "Parser refactor", "status": "blocked", "_manual": true, "conv_ids": ["c1", "c2"]},
                {"id": "s-done", "title": "No IDs", "status": "done", "_manual": true}
            ],
            "tomorrow": [
                {"id": "t1", "text": "ship the fix", "done": true},
                {"id": "t-m", "text": "call the dentist", "done": false, "_manual": true},
                {"id": "t-m2", "text": "fix the login bug", "done": false, "_manual": true}
            ],
            "tasks": [{"id": "legacy", "text": "old", "_todo": true}]
        });
        let mut fresh = json!({
            "streams": [
                {"id": "s-new", "title": "Rework parsing", "status": "in_progress", "conv_ids": ["c1"]},
                {"id": "s-new2", "title": "No IDs!", "status": "in_progress", "remaining": "x"}
            ],
            "tomorrow": [
                {"id": "tn1", "text": "ship the fix", "done": false},
                {"id": "tn2", "text": "fix the login bug problem", "done": false}
            ],
            "tasks": []
        });
        merge_manual_state(&mut fresh, &existing);
        assert_eq!(fresh["streams"][0]["status"], "blocked");
        assert_eq!(fresh["streams"][0]["_manual"], true);
        assert_eq!(fresh["streams"][1]["status"], "done");
        assert!(fresh["streams"][1]["remaining"].is_null());
        assert_eq!(fresh["tomorrow"][0]["done"], true);
        assert_eq!(fresh["tomorrow"].as_array().unwrap().len(), 3);
        assert_eq!(fresh["tomorrow"][2]["id"], "t-m");
        assert_eq!(fresh["tasks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_mark_and_close_yesterday() {
        let mut prev = json!({
            "tomorrow": [
                {"id": "t1", "text": "修复图片回显", "done": false},
                {"id": "t2", "text": "undone item", "done": false},
                {"id": "t3", "text": "already done", "done": true}
            ]
        });
        let (changed, _) = mark_yesterday_todos_done(&mut prev, &[json!("修复图片回显问题")], &[]);
        assert_eq!(changed, 1);
        assert_eq!(prev["tomorrow"][0]["done"], true);

        let (unfinished, closed) = close_yesterday_remaining_todos(&mut prev, "2026-06-27");
        assert_eq!(closed, 1);
        assert_eq!(unfinished.len(), 1);
        assert_eq!(unfinished[0]["text"], "undone item");
        assert_eq!(prev["tomorrow"][1]["done"], true);
        assert_eq!(prev["tomorrow"][1]["_auto_closed"], true);
    }
}

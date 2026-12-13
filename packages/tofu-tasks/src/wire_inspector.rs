//! Request Inspector Turn grouping and conversation wire feed folding.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::util::{as_int_like, is_truthy, truncate_chars, value_to_py_str};

const WIRE_FEED_MESSAGE_CAP: usize = 2000;

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

/// Canonical JSON matching Python `json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`.
pub(crate) fn write_canonical_json(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                write_canonical_json(&map[*key], out);
            }
            out.push('}');
        }
    }
}

pub(crate) fn canonical_json(val: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(val, &mut out);
    out
}

fn shared_prefix_len(prev: &[Value], cur: &[Value]) -> usize {
    let n = prev.len().min(cur.len());
    let mut k = 0usize;
    while k < n && canonical_json(&prev[k]) == canonical_json(&cur[k]) {
        k += 1;
    }
    k
}

fn wire_message_text(msg: &Value) -> String {
    let content = msg.get("content");
    if let Some(arr) = content.and_then(Value::as_array) {
        let joined: Vec<String> = arr
            .iter()
            .filter_map(|b| {
                let obj = b.as_object()?;
                if obj.get("type").and_then(Value::as_str) == Some("text") {
                    Some(val_str_or_empty(obj.get("text")))
                } else {
                    None
                }
            })
            .collect();
        return joined.join(" ").trim().to_string();
    }
    val_str_or_empty(content).trim().to_string()
}

fn wire_turn_preview(messages: &[Value]) -> String {
    for m in messages {
        if m.is_object() && m.get("role").and_then(Value::as_str) == Some("user") {
            let text = wire_message_text(m);
            if !text.is_empty() {
                return truncate_chars(&text, 80);
            }
        }
    }
    String::new()
}

/// Fold ordered Turn wire snapshots and child agent streams into a bounded Request Inspector feed.
pub fn fold_conv_wire_assemble(
    conv_id: &str,
    page_read_error: bool,
    page_has_more: bool,
    turn_entries: &[Value],
) -> Value {
    let mut out = Map::new();
    out.insert("convId".to_string(), Value::String(conv_id.to_string()));
    out.insert("coverage".to_string(), Value::String("full".to_string()));
    if page_read_error {
        out.insert("readError".to_string(), Value::Bool(true));
    }
    if page_has_more {
        out.insert("coverage".to_string(), Value::String("partial".to_string()));
        out.insert(
            "coverageReason".to_string(),
            Value::String("task-limit".to_string()),
        );
    }
    let mut read_bounds: Vec<Value> = Vec::new();
    let mut feed: Vec<Value> = Vec::new();
    let mut sections: Vec<Value> = Vec::new();
    let mut nav_turns: Vec<Value> = Vec::new();
    let mut prev: Vec<Value> = Vec::new();

    for entry in turn_entries {
        let turn_id = val_str_or_empty(entry.get("turnId"));
        let task_id = val_str_or_empty(entry.get("taskId"));
        let created_at = as_int_like(entry.get("createdAt")).unwrap_or(0);
        let live = is_truthy(entry.get("live"));
        let status = val_str_or_empty(entry.get("status"));
        let mut read_ok = !is_truthy(entry.get("readError"));
        if !read_ok {
            out.insert("readError".to_string(), Value::Bool(true));
        }
        if let Some(bound) = entry.get("readBound").filter(|v| v.is_object()) {
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.insert(
                "coverageReason".to_string(),
                Value::String(val_str_or_empty(bound.get("reason"))),
            );
            read_bounds.push(bound.clone());
        }
        if is_truthy(entry.get("snapshotReadFailed")) {
            read_ok = false;
            out.insert("readError".to_string(), Value::Bool(true));
        }

        let mut divider = Map::new();
        divider.insert("type".to_string(), Value::String("turn".to_string()));
        divider.insert("msgIndex".to_string(), Value::from(feed.len() as i64));
        divider.insert("turnId".to_string(), Value::String(turn_id.clone()));
        divider.insert("taskId".to_string(), Value::String(task_id.clone()));
        divider.insert("createdAt".to_string(), Value::from(created_at));
        divider.insert("live".to_string(), Value::Bool(live));
        divider.insert("status".to_string(), Value::String(status.clone()));

        let mut nav = Map::new();
        nav.insert("turnId".to_string(), Value::String(turn_id));
        nav.insert("taskId".to_string(), Value::String(task_id));
        nav.insert("msgIndex".to_string(), Value::from(feed.len() as i64));
        nav.insert("createdAt".to_string(), Value::from(created_at));
        nav.insert("live".to_string(), Value::Bool(live));
        nav.insert("status".to_string(), Value::String(status));
        nav.insert("preview".to_string(), Value::String(String::new()));

        if !read_ok {
            divider.insert("readError".to_string(), Value::Bool(true));
            nav.insert("readError".to_string(), Value::Bool(true));
        }

        let msgs_opt = entry
            .get("messages")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        let Some(msgs) = msgs_opt else {
            if read_ok {
                divider.insert("expired".to_string(), Value::Bool(true));
                nav.insert("expired".to_string(), Value::Bool(true));
            }
            sections.push(Value::Object(divider));
            nav_turns.push(Value::Object(nav));
            prev.clear();
            continue;
        };

        let k = if !prev.is_empty() {
            shared_prefix_len(&prev, msgs)
        } else {
            0
        };
        if !prev.is_empty() && k < prev.len() {
            sections.push(json!({
                "type": "rebuild",
                "msgIndex": feed.len() as i64,
                "kept": k as i64,
                "dropped": (prev.len() - k) as i64,
            }));
        }
        let preview = {
            let p = wire_turn_preview(&msgs[k..]);
            if !p.is_empty() {
                p
            } else {
                wire_turn_preview(msgs)
            }
        };
        nav.insert("preview".to_string(), Value::String(preview.clone()));
        divider.insert("preview".to_string(), Value::String(preview));
        sections.push(Value::Object(divider));
        feed.extend(msgs[k..].iter().cloned());
        prev = msgs.clone();

        if is_truthy(entry.get("childDiscoveryFailed")) {
            out.insert("readError".to_string(), Value::Bool(true));
        }
        if is_truthy(entry.get("childLimit")) {
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.insert(
                "coverageReason".to_string(),
                Value::String("child-limit".to_string()),
            );
        }
        if let Some(children) = entry.get("children").and_then(Value::as_array) {
            for child in children {
                if let Some(bound) = child.get("readBound").filter(|v| v.is_object()) {
                    out.insert("coverage".to_string(), Value::String("partial".to_string()));
                    out.insert(
                        "coverageReason".to_string(),
                        Value::String(val_str_or_empty(bound.get("reason"))),
                    );
                    read_bounds.push(bound.clone());
                }
                if is_truthy(child.get("readFailed")) {
                    out.insert("readError".to_string(), Value::Bool(true));
                    continue;
                }
                let Some(cmsgs) = child.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                let cid = val_str_or_empty(child.get("taskId"));
                let agent_id = cid.rsplit("#agent:").next().unwrap_or(&cid).to_string();
                let ck = shared_prefix_len(msgs, cmsgs);
                sections.push(json!({
                    "type": "agent",
                    "msgIndex": feed.len() as i64,
                    "agentId": agent_id,
                    "taskId": cid,
                    "keptPrefix": ck as i64,
                }));
                feed.extend(cmsgs[ck..].iter().cloned());
            }
        }
        nav_turns.push(Value::Object(nav));
    }

    if feed.len() > WIRE_FEED_MESSAGE_CAP {
        let keep_from = feed.len() - WIRE_FEED_MESSAGE_CAP;
        let mut cut = 0usize;
        let mut dropped = 0usize;
        let turn_dividers: Vec<usize> = sections
            .iter()
            .filter(|s| s.get("type").and_then(Value::as_str) == Some("turn"))
            .map(|s| as_int_like(s.get("msgIndex")).unwrap_or(0).max(0) as usize)
            .collect();
        for (i, &msg_idx) in turn_dividers.iter().enumerate() {
            if msg_idx <= keep_from && i + 1 < turn_dividers.len() {
                cut = msg_idx;
                dropped = i;
            } else {
                break;
            }
        }
        if cut > 0 {
            feed.drain(..cut);
            let cut_i64 = cut as i64;
            sections = sections
                .into_iter()
                .filter_map(|mut s| {
                    let idx = as_int_like(s.get("msgIndex")).unwrap_or(0);
                    if idx >= cut_i64 {
                        if let Some(obj) = s.as_object_mut() {
                            obj.insert("msgIndex".to_string(), Value::from(idx - cut_i64));
                        }
                        Some(s)
                    } else {
                        None
                    }
                })
                .collect();
            nav_turns = nav_turns
                .into_iter()
                .skip(dropped)
                .map(|mut t| {
                    let idx = as_int_like(t.get("msgIndex")).unwrap_or(0);
                    if let Some(obj) = t.as_object_mut() {
                        obj.insert("msgIndex".to_string(), Value::from(idx - cut_i64));
                    }
                    t
                })
                .collect();
            out.insert("olderTurnsDropped".to_string(), Value::from(dropped as i64));
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.entry("coverageReason".to_string())
                .or_insert_with(|| Value::String("feed-cap".to_string()));
        }
    }

    if !read_bounds.is_empty() {
        out.insert("eventReadBounds".to_string(), Value::Array(read_bounds));
    }
    out.insert("messages".to_string(), Value::Array(feed));
    out.insert("sections".to_string(), Value::Array(sections));
    out.insert("turns".to_string(), Value::Array(nav_turns));
    Value::Object(out)
}

/// Group conversation task rows by Turn and select each Turn's authoritative attempt.
pub fn group_wire_turns(rows: &[Value]) -> Vec<Value> {
    let mut by_turn: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows {
        if is_truthy(row.get("isSwarmAgent")) {
            continue;
        }
        let tid = val_str_or_empty(row.get("turnId"));
        let key = if !tid.is_empty() {
            tid
        } else {
            format!("__task__{}", val_str_or_empty(row.get("taskId")))
        };
        by_turn.entry(key).or_default().push(row.clone());
    }
    let mut ordered: Vec<(String, Vec<Value>)> = by_turn.into_iter().collect();
    ordered.sort_by_key(|(_, runs)| {
        runs.iter()
            .map(|r| as_int_like(r.get("createdAt")).unwrap_or(0))
            .min()
            .unwrap_or(0)
    });
    let mut out = Vec::with_capacity(ordered.len());
    for (raw_turn_id, mut runs) in ordered {
        let turn_id = if raw_turn_id.starts_with("__task__") {
            String::new()
        } else {
            raw_turn_id
        };
        runs.sort_by(|a, b| {
            let ca = as_int_like(a.get("createdAt")).unwrap_or(0);
            let cb = as_int_like(b.get("createdAt")).unwrap_or(0);
            ca.cmp(&cb).then_with(|| {
                val_str_or_empty(a.get("taskId")).cmp(&val_str_or_empty(b.get("taskId")))
            })
        });
        let auth = runs
            .iter()
            .rev()
            .find(|r| is_truthy(r.get("hasEvents")) || is_truthy(r.get("live")))
            .or_else(|| runs.last())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        out.push(json!({
            "turnId": turn_id,
            "auth": auth,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_and_shared_prefix_match_python() {
        let a = json!({"b": 1, "a": "测试"});
        assert_eq!(canonical_json(&a), "{\"a\":\"测试\",\"b\":1}");
        let prev = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "ok"}),
        ];
        let cur = vec![
            json!({"content": "hi", "role": "user"}),
            json!({"role": "assistant", "content": "changed"}),
        ];
        assert_eq!(shared_prefix_len(&prev, &cur), 1);
    }

    #[test]
    fn groups_turns_and_folds_wire_feed() {
        let groups = group_wire_turns(&[
            json!({"turnId": "t1", "taskId": "a1", "createdAt": 100, "hasEvents": true}),
            json!({"turnId": "t1", "taskId": "a2", "createdAt": 200, "hasEvents": false}),
            json!({"turnId": "t2", "taskId": "a3", "createdAt": 150, "isSwarmAgent": true}),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["auth"]["taskId"], "a1");

        let folded = fold_conv_wire_assemble(
            "conv-1",
            false,
            false,
            &[
                json!({
                    "turnId": "t1",
                    "taskId": "a1",
                    "createdAt": 100,
                    "status": "completed",
                    "messages": [
                        {"role": "user", "content": "hello"},
                        {"role": "assistant", "content": "hi"}
                    ],
                }),
                json!({
                    "turnId": "t2",
                    "taskId": "a2",
                    "createdAt": 200,
                    "status": "completed",
                    "messages": [
                        {"role": "user", "content": "hello"},
                        {"role": "assistant", "content": "hi"},
                        {"role": "user", "content": "follow up"}
                    ],
                }),
            ],
        );
        assert_eq!(folded["coverage"], "full");
        assert_eq!(folded["messages"].as_array().unwrap().len(), 3);
        assert_eq!(folded["turns"][1]["preview"], "follow up");
    }

    #[test]
    fn groups_task_only_rows_breaks_ties_and_folds_errors_rebuilds_children_and_feed_cap() {
        // Grouping without turnId falls back to taskId key and emits empty turnId; tie-breaks by taskId.
        let groups = group_wire_turns(&[
            json!({"taskId": "t-b", "createdAt": 200}),
            json!({"taskId": "t-a", "createdAt": 100}),
            json!({"turnId": "turn-1", "taskId": "a1", "createdAt": 150, "hasEvents": false}),
            json!({"turnId": "turn-1", "taskId": "a2", "createdAt": 150, "live": true}),
        ]);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0]["turnId"], "");
        assert_eq!(groups[0]["auth"]["taskId"], "t-a");
        assert_eq!(groups[1]["turnId"], "turn-1");
        assert_eq!(groups[1]["auth"]["taskId"], "a2");
        assert_eq!(groups[2]["auth"]["taskId"], "t-b");

        // Folding: page flags, expired turn, rebuild divergence, array text preview, children + child errors.
        let folded = fold_conv_wire_assemble(
            "conv-2",
            true,
            true,
            &[
                json!({
                    "turnId": "t0",
                    "taskId": "a0",
                    "createdAt": 10,
                    "status": "completed",
                    "messages": []
                }),
                json!({
                    "turnId": "t1",
                    "taskId": "a1",
                    "createdAt": 20,
                    "status": "completed",
                    "readBound": {"reason": "byte-limit"},
                    "childDiscoveryFailed": true,
                    "childLimit": true,
                    "messages": [
                        {"role": "user", "content": [{"type": "text", "text": "block preview"}]},
                        {"role": "assistant", "content": "r1"}
                    ],
                    "children": [
                        {"taskId": "a1#agent:worker-1", "readFailed": true, "readBound": {"reason": "child-bound"}},
                        {
                            "taskId": "a1#agent:worker-2",
                            "messages": [
                                {"role": "user", "content": [{"type": "text", "text": "block preview"}]},
                                {"role": "assistant", "content": "child answer"}
                            ]
                        }
                    ]
                }),
                json!({
                    "turnId": "t2",
                    "taskId": "a2",
                    "createdAt": 30,
                    "status": "failed",
                    "snapshotReadFailed": true,
                    "messages": [
                        {"role": "user", "content": "compacted replacement"}
                    ]
                }),
            ],
        );
        assert_eq!(folded["readError"], true);
        assert_eq!(folded["coverage"], "partial");
        assert_eq!(folded["eventReadBounds"].as_array().unwrap().len(), 2);
        // t0 expired.
        assert_eq!(folded["turns"][0]["expired"], true);
        // t1 preview extracted from content text block + child agent section emitted with keptPrefix=1.
        assert_eq!(folded["turns"][1]["preview"], "block preview");
        let sections = folded["sections"].as_array().unwrap();
        let agent_sec = sections.iter().find(|s| s["type"] == "agent").unwrap();
        assert_eq!(agent_sec["agentId"], "worker-2");
        assert_eq!(agent_sec["keptPrefix"], 1);
        // t2 diverged from t1 (kept=0, dropped=2) -> rebuild section emitted and readError propagated.
        let rebuild_sec = sections.iter().find(|s| s["type"] == "rebuild").unwrap();
        assert_eq!(rebuild_sec["kept"], 0);
        assert_eq!(rebuild_sec["dropped"], 2);
        assert_eq!(folded["turns"][2]["readError"], true);

        // WIRE_FEED_MESSAGE_CAP (2000): drops oldest whole turns only while >= 2000 messages
        // remain; when dropping turn 0 would leave < 2000, all turns are retained.
        let big_msgs = |tag: &str, count: usize| -> Vec<Value> {
            (0..count)
                .map(|i| json!({"role": "user", "content": format!("{tag}-{i}")}))
                .collect()
        };
        let keep_all = fold_conv_wire_assemble(
            "conv-keep",
            false,
            false,
            &[
                json!({"turnId": "t1", "taskId": "a1", "createdAt": 1, "messages": big_msgs("t1", 1200)}),
                json!({"turnId": "t2", "taskId": "a2", "createdAt": 2, "messages": big_msgs("t2", 1200)}),
            ],
        );
        assert_eq!(keep_all["coverage"], "full");
        assert_eq!(keep_all["messages"].as_array().unwrap().len(), 2400);

        let capped = fold_conv_wire_assemble(
            "conv-cap",
            false,
            false,
            &[
                json!({"turnId": "t1", "taskId": "a1", "createdAt": 1, "messages": big_msgs("t1", 300)}),
                json!({"turnId": "t2", "taskId": "a2", "createdAt": 2, "messages": big_msgs("t2", 1000)}),
                json!({"turnId": "t3", "taskId": "a3", "createdAt": 3, "messages": big_msgs("t3", 1000)}),
            ],
        );
        assert_eq!(capped["coverage"], "partial");
        assert_eq!(capped["coverageReason"], "feed-cap");
        assert_eq!(capped["olderTurnsDropped"], 1);
        assert_eq!(capped["messages"].as_array().unwrap().len(), 2000);
        assert_eq!(capped["turns"].as_array().unwrap().len(), 2);
        assert_eq!(capped["turns"][0]["turnId"], "t2");
        assert_eq!(capped["turns"][0]["msgIndex"], 0);
        assert_eq!(capped["turns"][1]["turnId"], "t3");
        assert_eq!(capped["turns"][1]["msgIndex"], 1000);
    }
}

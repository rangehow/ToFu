//! Office facts pure diff engine, watermark advancement, and fact projection builders.
//!
//! Ported from `lib/router/office_facts.py`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;
use crate::util::py_int_or_zero;

const ATTEMPT_TASK: &str = "conversation-attempt:";
const DOCUMENT_FIELDS: &[&str] = &[
    "conversationId",
    "projectPath",
    "assignmentId",
    "coordinatorId",
    "revision",
    "turnId",
];

fn report_fact(lead: &Value, pointer: &Value) -> Value {
    let cid = lead
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tid = pointer.get("turnId").and_then(Value::as_str).unwrap_or("");
    json!({
        "fact": "report",
        "key": format!("report:{cid}:{tid}"),
        "conversationId": cid,
        "source": "coordinator_report",
        "projectPath": lead.get("projectPath").cloned().unwrap_or(Value::Null),
        "turnId": tid,
        "ordinal": pointer.get("ordinal").cloned().unwrap_or(Value::Null),
        "reportKind": pointer.get("kind").cloned().unwrap_or(Value::Null),
        "unread": pointer.get("unread").cloned().unwrap_or(Value::Null),
    })
}

fn message_fact(lead: &Value, message: &Value) -> Value {
    let mid = message.get("id").and_then(Value::as_str).unwrap_or("");
    json!({
        "fact": "report",
        "key": format!("message:{mid}"),
        "conversationId": lead.get("conversationId").cloned().unwrap_or(Value::Null),
        "source": "project_message",
        "projectPath": lead.get("projectPath").cloned().unwrap_or(Value::Null),
        "messageId": mid,
        "senderId": message.get("sender").cloned().unwrap_or(Value::Null),
    })
}

fn result_fact(result: &Value) -> Value {
    let mut map = result.as_object().cloned().unwrap_or_default();
    let aid = map
        .get("assignmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rev = map
        .get("revision")
        .map(|v| v.to_string())
        .unwrap_or_default();
    let key = format!("result:{aid}:{rev}");
    map.insert("fact".to_string(), json!("report"));
    map.insert("key".to_string(), json!(key));
    map.insert("source".to_string(), json!("assignment_result"));
    Value::Object(map)
}

fn document_fact(result: &Value) -> Value {
    let src = result.as_object();
    let aid = src
        .and_then(|m| m.get("assignmentId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let rev = src
        .and_then(|m| m.get("revision"))
        .map(|v| v.to_string())
        .unwrap_or_default();
    let mut map = Map::new();
    map.insert("fact".to_string(), json!("document"));
    map.insert("key".to_string(), json!(format!("document:{aid}:{rev}")));
    map.insert("source".to_string(), json!("accepted_result"));
    if let Some(m) = src {
        for &f in DOCUMENT_FIELDS {
            if let Some(v) = m.get(f) {
                map.insert(f.to_string(), v.clone());
            }
        }
    }
    Value::Object(map)
}

fn question_fact(lead: &Value, question: &Value) -> Value {
    let mut map = question.as_object().cloned().unwrap_or_default();
    let cid = lead
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gid = map.get("guidanceId").and_then(Value::as_str).unwrap_or("");
    let key = format!("question:{cid}:{gid}");
    map.insert("fact".to_string(), json!("decision"));
    map.insert("key".to_string(), json!(key));
    map.insert("conversationId".to_string(), json!(cid));
    map.insert("source".to_string(), json!("owner_question"));
    map.insert(
        "projectPath".to_string(),
        lead.get("projectPath").cloned().unwrap_or(Value::Null),
    );
    Value::Object(map)
}

fn board_fact(lead: &Value, revision: &Value) -> Value {
    let path = lead
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "fact": "board",
        "key": format!("board:{path}"),
        "conversationId": lead.get("conversationId").cloned().unwrap_or(Value::Null),
        "source": "task_board",
        "projectPath": path,
        "revision": revision,
    })
}

fn advance_watermark(payload: &Value) -> Value {
    let mut committed: BTreeSet<String> = payload
        .get("committed")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let complete = payload
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let built = payload
        .get("built")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let watermark = payload.get("watermark").and_then(Value::as_i64);
    let watermark_ids: HashSet<String> = payload
        .get("watermark_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    if let Some(wm) = watermark {
        for r in rows {
            if let Some(pair) = r.as_array() {
                let cid = pair.first().and_then(Value::as_str).unwrap_or("");
                let updated = py_int_or_zero(pair.get(1));
                if !(updated == wm && watermark_ids.contains(cid)) {
                    committed.insert(cid.to_string());
                }
            }
        }
    }

    let (new_wm, new_wm_ids): (Option<i64>, Vec<String>) = if !rows.is_empty() {
        let newest = rows
            .iter()
            .filter_map(|r| r.as_array().and_then(|p| p.get(1)).and_then(Value::as_i64))
            .max()
            .unwrap_or(0);
        let mut at_newest: BTreeSet<String> = rows
            .iter()
            .filter_map(|r| {
                let pair = r.as_array()?;
                let cid = pair.first()?.as_str()?;
                let updated = pair.get(1)?.as_i64()?;
                if updated == newest {
                    Some(cid.to_string())
                } else {
                    None
                }
            })
            .collect();
        if watermark == Some(newest) {
            for id in watermark_ids {
                at_newest.insert(id);
            }
        }
        (Some(newest), at_newest.into_iter().collect())
    } else if watermark.is_none() {
        (Some(0), Vec::new())
    } else {
        (watermark, watermark_ids.into_iter().collect())
    };

    json!({
        "committed": committed.into_iter().collect::<Vec<_>>(),
        "everything": !built || !complete,
        "watermark": new_wm,
        "watermark_ids": new_wm_ids,
    })
}

fn compute_busy_step(payload: &Value) -> Value {
    let raw_running = payload.get("running").and_then(Value::as_object);
    let terminal_in: HashSet<String> = payload
        .get("terminal_tasks")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let prev_suspects = payload.get("suspects").and_then(Value::as_object);
    let committed: HashSet<String> = payload
        .get("committed")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let everything = payload
        .get("everything")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut live_tasks = HashSet::new();
    if let Some(m) = raw_running {
        for v in m.values() {
            if let Some(s) = v.as_str() {
                live_tasks.insert(s.to_string());
            }
        }
    }
    let terminal_tasks: Vec<String> = terminal_in.intersection(&live_tasks).cloned().collect();
    let term_set: HashSet<&str> = terminal_tasks.iter().map(String::as_str).collect();

    let mut filtered_running = Map::new();
    if let Some(m) = raw_running {
        for (cid, tid_val) in m {
            if let Some(tid) = tid_val.as_str() {
                if !term_set.contains(tid) {
                    filtered_running.insert(cid.clone(), json!(tid));
                }
            }
        }
    }

    let mut suspects = Map::new();
    if let Some(ps) = prev_suspects {
        for (cid, tid_val) in ps {
            if filtered_running.get(cid) == Some(tid_val) {
                suspects.insert(cid.clone(), tid_val.clone());
            }
        }
    }
    for (cid, tid_val) in &filtered_running {
        if let Some(tid) = tid_val.as_str() {
            if tid.starts_with(ATTEMPT_TASK) && (everything || committed.contains(cid)) {
                suspects.insert(cid.clone(), json!(tid));
            }
        }
    }

    let running_attempts: Vec<String> = filtered_running
        .values()
        .filter_map(Value::as_str)
        .filter_map(|t| t.strip_prefix(ATTEMPT_TASK))
        .map(ToString::to_string)
        .collect();

    json!({
        "terminal_tasks": terminal_tasks,
        "running": Value::Object(filtered_running),
        "suspects": Value::Object(suspects),
        "running_attempts": running_attempts,
    })
}

fn build_busy_facts(payload: &Value) -> Value {
    let running = payload.get("running").and_then(Value::as_object);
    let placements = payload.get("placements").and_then(Value::as_object);
    let previous = payload
        .get("previous")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut facts = Map::new();
    if let Some(rmap) = running {
        for (cid, tid_val) in rmap {
            let tid = tid_val.as_str().unwrap_or("");
            let key = format!("busy:{cid}");
            let mut fact = Map::new();
            fact.insert("fact".to_string(), json!("busy"));
            fact.insert("key".to_string(), json!(key));
            fact.insert("conversationId".to_string(), json!(cid));
            fact.insert("source".to_string(), json!("attempt"));
            if let Some(aid) = tid.strip_prefix(ATTEMPT_TASK) {
                fact.insert("attemptId".to_string(), json!(aid));
            }
            if let Some(pl) = placements
                .and_then(|p| p.get(tid))
                .and_then(Value::as_object)
            {
                for (k, v) in pl {
                    fact.insert(k.clone(), v.clone());
                }
            }
            facts.insert(key, Value::Object(fact));
        }
    }
    let ended: Vec<Value> = previous
        .iter()
        .filter(|prev| {
            let k = prev.get("key").and_then(Value::as_str).unwrap_or("");
            let cur_aid = facts.get(k).and_then(|f| f.get("attemptId"));
            let prev_aid = prev.get("attemptId");
            cur_aid != prev_aid
        })
        .cloned()
        .collect();
    json!({ "facts": Value::Object(facts), "ended": ended })
}

fn commit_diff(payload: &Value) -> Value {
    let mut state_facts = payload
        .get("facts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut state_groups: BTreeMap<String, BTreeSet<String>> = payload
        .get("groups_index")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let set = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), set)
                })
                .collect()
        })
        .unwrap_or_default();
    let incoming_groups = payload.get("groups").and_then(Value::as_object);

    let mut changes: Vec<Value> = Vec::new();
    if let Some(inc) = incoming_groups {
        for (group, group_facts_val) in inc {
            let Some(group_facts) = group_facts_val.as_object() else {
                continue;
            };
            let prev_keys = state_groups.get(group).cloned().unwrap_or_default();
            let new_keys: BTreeSet<String> = group_facts.keys().cloned().collect();

            for key in prev_keys.difference(&new_keys) {
                if let Some(old_fact) = state_facts.remove(key) {
                    changes.push(json!(["cleared", old_fact]));
                }
            }
            for key in &new_keys {
                let new_fact = &group_facts[key];
                if state_facts.get(key) != Some(new_fact) {
                    changes.push(json!(["set", new_fact]));
                }
            }
            for (k, v) in group_facts {
                state_facts.insert(k.clone(), v.clone());
            }
            if new_keys.is_empty() {
                state_groups.remove(group);
            } else {
                state_groups.insert(group.clone(), new_keys);
            }
        }
    }

    let groups_index: Map<String, Value> = state_groups
        .into_iter()
        .map(|(k, s)| (k, json!(s.into_iter().collect::<Vec<_>>())))
        .collect();

    json!({
        "facts": Value::Object(state_facts),
        "groups_index": Value::Object(groups_index),
        "changes": changes,
    })
}

pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "report_fact" => Ok(json!({
            "fact": report_fact(
                payload.get("lead").unwrap_or(&Value::Null),
                payload.get("pointer").unwrap_or(&Value::Null),
            )
        })),
        "message_fact" => Ok(json!({
            "fact": message_fact(
                payload.get("lead").unwrap_or(&Value::Null),
                payload.get("message").unwrap_or(&Value::Null),
            )
        })),
        "result_fact" => Ok(json!({
            "fact": result_fact(payload.get("result").unwrap_or(&Value::Null))
        })),
        "document_fact" => Ok(json!({
            "fact": document_fact(payload.get("result").unwrap_or(&Value::Null))
        })),
        "question_fact" => Ok(json!({
            "fact": question_fact(
                payload.get("lead").unwrap_or(&Value::Null),
                payload.get("question").unwrap_or(&Value::Null),
            )
        })),
        "board_fact" => Ok(json!({
            "fact": board_fact(
                payload.get("lead").unwrap_or(&Value::Null),
                payload.get("revision").unwrap_or(&Value::Null),
            )
        })),
        "advance_watermark" => Ok(advance_watermark(payload)),
        "busy_step" => Ok(compute_busy_step(payload)),
        "build_busy_facts" => Ok(build_busy_facts(payload)),
        "build_alarm_facts" => {
            let alarms = payload
                .get("alarms")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let fallback = payload
                .get("fallback")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut out = Map::new();
            for a in alarms {
                let cid = a
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(fallback);
                if cid.is_empty() {
                    continue;
                }
                let sid = a.get("signalId").and_then(Value::as_str).unwrap_or("");
                let key = format!("alarm:{sid}");
                out.insert(
                    key.clone(),
                    json!({
                        "fact": "alarm",
                        "key": key,
                        "conversationId": cid,
                        "source": "watchdog_signal",
                        "signalId": sid,
                    }),
                );
            }
            Ok(json!({ "facts": Value::Object(out) }))
        }
        "commit_diff" => Ok(commit_diff(payload)),
        _ => Err(RpcError::unknown_op(format!(
            "router.office_facts.{sub_op}"
        ))),
    }
}

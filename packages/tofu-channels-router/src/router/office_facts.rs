//! Office facts pure diff engine, watermark advancement, and fact projection builders.
//!
//! Ported from `packages/tofu-channels-router/src/router`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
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

pub fn report_fact(lead: &Value, pointer: &Value) -> Value {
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

pub fn message_fact(lead: &Value, message: &Value) -> Value {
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

pub fn result_fact(result: &Value) -> Value {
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

pub fn document_fact(result: &Value) -> Value {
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

pub fn question_fact(lead: &Value, question: &Value) -> Value {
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

pub fn board_fact(lead: &Value, revision: &Value) -> Value {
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

pub fn build_busy_facts(payload: &Value) -> Value {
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

fn plan_leads(payload: &Value) -> Value {
    let leads = payload
        .get("leads")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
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
    let projects: HashSet<String> = payload
        .get("projects")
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
    let group_names: Vec<String> = match payload.get("groups").and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect(),
        None => payload
            .get("groups_index")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default(),
    };

    let mut lead_ids: HashSet<String> = HashSet::new();
    let mut touched: Vec<String> = Vec::new();
    let mut watchdog_id: Option<String> = None;
    for lead in leads {
        let cid = lead
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if cid.is_empty() {
            continue;
        }
        lead_ids.insert(cid.to_string());
        if watchdog_id.is_none() && lead.get("watchdog").and_then(Value::as_bool) == Some(true) {
            watchdog_id = Some(cid.to_string());
        }
        let project = lead
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        if everything || committed.contains(cid) || projects.contains(project) {
            touched.push(cid.to_string());
        }
    }
    let mut clear: Vec<String> = Vec::new();
    for group in &group_names {
        let (kind, lead_id) = match group.split_once(':') {
            Some(parts) => parts,
            None => (group.as_str(), ""),
        };
        if matches!(kind, "report" | "message" | "question" | "board")
            && !lead_ids.contains(lead_id)
        {
            clear.push(group.clone());
        }
    }
    let read_alarms = everything
        || watchdog_id
            .as_deref()
            .is_some_and(|cid| committed.contains(cid));
    json!({
        "touched": touched,
        "lead_ids": lead_ids.into_iter().collect::<Vec<_>>(),
        "clear": clear,
        "read_alarms": read_alarms,
        "watchdog": watchdog_id,
    })
}

fn build_lead_groups(payload: &Value) -> Value {
    let touched = payload
        .get("touched")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let leads = payload
        .get("leads")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let reports = payload.get("reports").and_then(Value::as_object);
    let messages = payload.get("messages").and_then(Value::as_object);
    let questions = payload.get("questions").and_then(Value::as_object);
    let boards = payload.get("boards").and_then(Value::as_object);
    let mut groups = Map::new();
    for lead in touched {
        let cid = lead
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(pointer) = reports.and_then(|r| r.get(cid)) {
            let mut report_group = Map::new();
            let present =
                !pointer.is_null() && !pointer.as_object().is_some_and(|obj| obj.is_empty());
            if present {
                let fact = report_fact(lead, pointer);
                if let Some(key) = fact.get("key").and_then(Value::as_str) {
                    report_group.insert(key.to_string(), fact);
                }
            }
            groups.insert(format!("report:{cid}"), Value::Object(report_group));
        }

        if let Some(found) = questions.and_then(|q| q.get(cid)) {
            let mut question_group = Map::new();
            for question in found.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                let fact = question_fact(lead, question);
                if let Some(key) = fact.get("key").and_then(Value::as_str) {
                    question_group.insert(key.to_string(), fact);
                }
            }
            groups.insert(format!("question:{cid}"), Value::Object(question_group));
        }

        if let Some(revision) = boards.and_then(|b| b.get(cid)) {
            let mut board_group = Map::new();
            if !revision.is_null() {
                let fact = board_fact(lead, revision);
                if let Some(key) = fact.get("key").and_then(Value::as_str) {
                    board_group.insert(key.to_string(), fact);
                }
            }
            groups.insert(format!("board:{cid}"), Value::Object(board_group));
        }
    }
    for lead in leads {
        let cid = lead
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(found) = messages.and_then(|m| m.get(cid)).and_then(Value::as_array) else {
            continue;
        };
        let mut message_group = Map::new();
        for message in found {
            let fact = message_fact(lead, message);
            if let Some(key) = fact.get("key").and_then(Value::as_str) {
                message_group.insert(key.to_string(), fact);
            }
        }
        groups.insert(format!("message:{cid}"), Value::Object(message_group));
    }
    json!({ "groups": Value::Object(groups) })
}

fn merge_results(payload: &Value) -> Value {
    let baseline = payload
        .get("baseline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let catch_up = payload
        .get("catch_up")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut results: Map<String, Value> = payload
        .get("results")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut documents: Map<String, Value> = payload
        .get("documents")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if baseline || catch_up {
        for entry in payload
            .get("newest")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let conv = entry
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if baseline {
                results.retain(|_, fact| {
                    fact.get("coordinatorId").and_then(Value::as_str) != Some(conv)
                });
            }
            for result in entry
                .get("unreviewed")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                let fact = result_fact(result);
                if let Some(key) = fact.get("key").and_then(Value::as_str) {
                    results.insert(key.to_string(), fact);
                }
            }
            for result in entry
                .get("accepted")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                let fact = document_fact(result);
                if let Some(key) = fact.get("key").and_then(Value::as_str) {
                    documents.insert(key.to_string(), fact);
                }
            }
        }
    }
    for found in payload
        .get("ended_found")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let has_assignment = found
            .get("assignmentId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_coordinator = found
            .get("coordinatorId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_assignment || !has_coordinator {
            continue;
        }
        let fact = result_fact(found);
        if let Some(key) = fact.get("key").and_then(Value::as_str) {
            results.insert(key.to_string(), fact);
        }
    }
    let touched: HashSet<String> = payload
        .get("touched")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let review_facts: Vec<Value> = if baseline {
        Vec::new()
    } else {
        results
            .values()
            .filter(|fact| {
                fact.get("coordinatorId")
                    .and_then(Value::as_str)
                    .is_some_and(|cid| touched.contains(cid))
            })
            .cloned()
            .collect()
    };
    json!({
        "results": Value::Object(results),
        "documents": Value::Object(documents),
        "review_facts": review_facts,
    })
}

fn apply_reviews(payload: &Value) -> Value {
    let mut results: Map<String, Value> = payload
        .get("results")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut documents: Map<String, Value> = payload
        .get("documents")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(reviews) = payload.get("reviews").and_then(Value::as_object) {
        for (key, review) in reviews {
            let Some(fact) = results.get(key).cloned() else {
                continue;
            };
            results.remove(key);
            if review.get("decision").and_then(Value::as_str) == Some("accept") {
                let mut accepted = fact;
                if let Some(obj) = accepted.as_object_mut() {
                    if let Some(revision) = review.get("resultRevision") {
                        obj.insert("revision".to_string(), revision.clone());
                    }
                }
                let document = document_fact(&accepted);
                if let Some(doc_key) = document.get("key").and_then(Value::as_str) {
                    documents.insert(doc_key.to_string(), document);
                }
            }
        }
    }
    json!({ "results": Value::Object(results), "documents": Value::Object(documents) })
}

pub fn commit_diff(payload: &Value) -> Value {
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
        // Apply deletions across all incoming groups before upserts so migrating a
        // fact key (e.g. `board:{path}`) from an old group to a new group in the
        // same batch can never delete the newly upserted fact.
        let mut parsed_groups: Vec<(&String, &Map<String, Value>, BTreeSet<String>)> = Vec::new();
        let mut all_new_keys: BTreeSet<String> = BTreeSet::new();
        for (group, group_facts_val) in inc {
            let Some(group_facts) = group_facts_val.as_object() else {
                continue;
            };
            let new_keys: BTreeSet<String> = group_facts.keys().cloned().collect();
            all_new_keys.extend(new_keys.iter().cloned());
            parsed_groups.push((group, group_facts, new_keys));
        }

        for (group, _, new_keys) in &parsed_groups {
            let prev_keys = state_groups.get(*group).cloned().unwrap_or_default();
            for key in prev_keys.difference(new_keys) {
                if !all_new_keys.contains(key) {
                    if let Some(old_fact) = state_facts.remove(key) {
                        changes.push(json!(["cleared", old_fact]));
                    }
                }
            }
        }

        for (group, group_facts, new_keys) in parsed_groups {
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

/// Strongly-typed alarm fact projection (replaces `office_facts.build_alarm_facts`).
pub fn build_alarm_facts(alarms: &[Value], fallback: &str) -> Map<String, Value> {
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
    out
}

pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        // Single-source human todo projection: only live `PendingOwner`
        // redline cards from the `decisions` collection may be rendered by the
        // Studio inbox. No chat text is parsed for todos any more.
        "pending_decisions" => Ok(pending_decision_projection(payload)?),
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
            Ok(json!({ "facts": Value::Object(build_alarm_facts(alarms, fallback)) }))
        }
        "plan_leads" => Ok(plan_leads(payload)),
        "build_lead_groups" => Ok(build_lead_groups(payload)),
        "merge_results" => Ok(merge_results(payload)),
        "apply_reviews" => Ok(apply_reviews(payload)),
        "commit_diff" => Ok(commit_diff(payload)),
        _ => Err(RpcError::unknown_op(format!(
            "router.office_facts.{sub_op}"
        ))),
    }
}

/// Project the `decisions` collection into the only human-todo view the Studio
/// inbox is allowed to render: cards still `PendingOwner` at `now_ms` with an
/// unelapsed TTL. Expired cards are dropped from the projection (the sweeper
/// still records their auto-fallback durably) so a stale question can never be
/// shown as actionable.
fn pending_decision_projection(payload: &Value) -> Result<Value, RpcError> {
    use crate::router::decision_gate::{pending_owner_decisions, StoredRedlineDecision};

    let now_ms = payload
        .get("now_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value("now_ms is required"))?;

    let mut store: BTreeMap<String, StoredRedlineDecision> = BTreeMap::new();
    match payload.get("decisions") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let record: StoredRedlineDecision =
                    serde_json::from_value(item.clone()).map_err(|error| {
                        RpcError::value(format!("invalid redline decision: {error}"))
                    })?;
                store.insert(record.decision_id.clone(), record);
            }
        }
        Some(Value::Object(map)) => {
            for value in map.values() {
                let record: StoredRedlineDecision =
                    serde_json::from_value(value.clone()).map_err(|error| {
                        RpcError::value(format!("invalid redline decision: {error}"))
                    })?;
                store.insert(record.decision_id.clone(), record);
            }
        }
        Some(_) => return Err(RpcError::value("decisions must be an object or array")),
    }

    let live = pending_owner_decisions(&store, now_ms);
    let facts: Vec<Value> = live
        .iter()
        .map(|record| {
            json!({
                "fact": "decision",
                "key": format!("decision:{}", record.decision_id),
                "conversationId": record.coordinator_conv_id.clone(),
                "projectPath": record.project_path.clone(),
                "decisionId": record.decision_id.clone(),
                "nodeId": record.task_node_id.clone(),
                "category": record.category,
                "state": "pending_owner",
            })
        })
        .collect();
    Ok(json!({
        "decisions": live,
        "facts": facts,
        "source": "decisions",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_leads_touches_committed_and_project_scopes_and_clears_stale_groups() {
        let plan = plan_leads(&json!({
            "leads": [
                {"conversationId": "a", "projectPath": "/p"},
                {"conversationId": "b", "projectPath": "/q", "watchdog": true},
            ],
            "committed": ["b"],
            "projects": ["/p"],
            "everything": false,
            "groups": ["report:a", "report:gone", "board:a", "alarms", "question:b"],
        }));
        assert_eq!(plan["touched"], json!(["a", "b"]));
        assert_eq!(plan["clear"], json!(["report:gone"]));
        assert_eq!(plan["read_alarms"], json!(true));
        assert_eq!(plan["watchdog"], json!("b"));
    }

    #[test]
    fn plan_leads_reads_alarms_on_everything_and_skips_unwatched_clears() {
        let plan = plan_leads(&json!({
            "leads": [{"conversationId": "a", "projectPath": "/p"}],
            "committed": [],
            "projects": [],
            "everything": true,
            "groups": ["report:a", "message:a", "question:a", "board:a"],
        }));
        assert_eq!(plan["touched"], json!(["a"]));
        assert_eq!(plan["clear"], json!([]));
        assert_eq!(plan["read_alarms"], json!(true));
    }

    #[test]
    fn build_lead_groups_names_report_question_board_and_message_facts() {
        let built = build_lead_groups(&json!({
            "leads": [
                {"conversationId": "a", "projectPath": "/p"},
                {"conversationId": "b", "projectPath": "/q"},
            ],
            "touched": [{"conversationId": "a", "projectPath": "/p"}],
            "reports": {"a": {"turnId": "t1", "ordinal": 3, "kind": "progress", "unread": true}},
            "messages": {"b": [{"id": "m1", "sender": "lead-b"}]},
            "questions": {"a": [{"turnId": "t1", "guidanceId": "hg_1", "question": "Which?"}]},
            "boards": {"a": 7},
        }));
        let groups = built["groups"].as_object().expect("groups object");
        assert_eq!(groups["report:a"]["report:a:t1"]["fact"], json!("report"));
        assert_eq!(
            groups["report:a"]["report:a:t1"]["source"],
            json!("coordinator_report")
        );
        assert_eq!(
            groups["question:a"]["question:a:hg_1"]["fact"],
            json!("decision")
        );
        assert_eq!(groups["board:a"]["board:/p"]["revision"], json!(7));
        assert_eq!(groups["message:b"]["message:m1"]["fact"], json!("report"));
        assert_eq!(
            groups["message:b"]["message:m1"]["source"],
            json!("project_message")
        );
        assert!(!groups.contains_key("report:b"));
        assert!(!groups.contains_key("message:a"));
    }

    #[test]
    fn build_lead_groups_keeps_empty_touched_groups_to_clear_them() {
        let built = build_lead_groups(&json!({
            "leads": [{"conversationId": "a", "projectPath": "/p"}],
            "touched": [{"conversationId": "a", "projectPath": "/p"}],
            "reports": {"a": null},
            "questions": {"a": []},
            "boards": {"a": null},
        }));
        let groups = built["groups"].as_object().expect("groups object");
        assert_eq!(groups["report:a"], json!({}));
        assert_eq!(groups["question:a"], json!({}));
        assert_eq!(groups["board:a"], json!({}));
    }

    #[test]
    fn build_lead_groups_leaves_an_unread_source_group_untouched() {
        let built = build_lead_groups(&json!({
            "leads": [{"conversationId": "a", "projectPath": "/p"}],
            "touched": [{"conversationId": "a", "projectPath": "/p"}],
            "reports": {},
            "questions": {},
            "boards": {},
        }));
        assert_eq!(built["groups"], json!({}));
    }

    #[test]
    fn merge_results_applies_baseline_newest_and_ended_results() {
        let merged = merge_results(&json!({
            "results": {
                "result:as1:1": {"fact": "report", "key": "result:as1:1",
                                 "coordinatorId": "a", "assignmentId": "as1", "revision": 1},
            },
            "documents": {},
            "baseline": true,
            "catch_up": false,
            "newest": [{
                "conversationId": "a",
                "unreviewed": [{"assignmentId": "as2", "coordinatorId": "a", "revision": 2,
                                "conversationId": "w"}],
                "accepted": [{"assignmentId": "as3", "coordinatorId": "a", "revision": 3}],
            }],
            "ended_found": [{"assignmentId": "as4", "coordinatorId": "a", "revision": 4}],
            "touched": ["a"],
        }));
        let results = merged["results"].as_object().expect("results object");
        assert!(!results.contains_key("result:as1:1"));
        assert!(results.contains_key("result:as2:2"));
        assert!(results.contains_key("result:as4:4"));
        assert_eq!(merged["review_facts"], json!([]));
        let documents = merged["documents"].as_object().expect("documents object");
        assert_eq!(documents["document:as3:3"]["revision"], json!(3));
    }

    #[test]
    fn merge_results_names_reviews_for_touched_coordinators_only() {
        let merged = merge_results(&json!({
            "results": {
                "result:as1:1": {"fact": "report", "key": "result:as1:1",
                                 "coordinatorId": "a", "assignmentId": "as1", "revision": 1},
                "result:as2:1": {"fact": "report", "key": "result:as2:1",
                                 "coordinatorId": "other", "assignmentId": "as2", "revision": 1},
            },
            "documents": {},
            "baseline": false,
            "catch_up": false,
            "newest": [],
            "ended_found": [],
            "touched": ["a"],
        }));
        assert_eq!(
            merged["review_facts"],
            json!([{
                "fact": "report", "key": "result:as1:1",
                "coordinatorId": "a", "assignmentId": "as1", "revision": 1,
            }])
        );
    }

    #[test]
    fn apply_reviews_moves_an_accepted_result_to_its_document() {
        let applied = apply_reviews(&json!({
            "results": {
                "result:as1:1": {"fact": "report", "key": "result:as1:1", "source": "assignment_result",
                                 "coordinatorId": "a", "assignmentId": "as1", "revision": 1,
                                 "conversationId": "w", "projectPath": "/p", "turnId": "t"},
            },
            "documents": {},
            "reviews": {
                "result:as1:1": {"decision": "accept", "resultRevision": 5},
            },
        }));
        assert_eq!(applied["results"], json!({}));
        let documents = applied["documents"].as_object().expect("documents object");
        let document = &documents["document:as1:5"];
        assert_eq!(document["fact"], json!("document"));
        assert_eq!(document["source"], json!("accepted_result"));
        assert_eq!(document["revision"], json!(5));
    }

    #[test]
    fn apply_reviews_deletes_a_rejected_result_without_a_document() {
        let applied = apply_reviews(&json!({
            "results": {
                "result:as1:1": {"fact": "report", "key": "result:as1:1",
                                 "coordinatorId": "a", "assignmentId": "as1", "revision": 1},
            },
            "documents": {},
            "reviews": {"result:as1:1": {"decision": "reject", "resultRevision": 2}},
        }));
        assert_eq!(applied["results"], json!({}));
        assert_eq!(applied["documents"], json!({}));
    }

    #[test]
    fn pending_decisions_projection_only_returns_live_owner_cards() {
        let pending = json!({
            "decisionId": "dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ownerId": 1,
            "projectPath": "/workspace/p1",
            "coordinatorConvId": "conv-c1",
            "taskNodeId": "drop-col",
            "category": "destructive_data_delete",
            "redlineEvidence": "DROP COLUMN legacy_blob (irreversible)",
            "questionTitle": "Drop legacy_blob column?",
            "options": [
                {"optionId": "keep", "label": "Keep", "impactSummary": "Safe"},
                {"optionId": "drop", "label": "Drop", "impactSummary": "Frees 8GB"}
            ],
            "timeoutFallback": {"mode": "skip_as_safe_noop", "fallback_note": "Kept intact"},
            "expectedDagRevision": 2,
            "contextSha256": "ctx-v2",
            "createdAtMs": 10000,
            "state": {"state": "pending_owner", "expires_at_ms": 20000,
                      "presenter_surface": "studio_unified_inbox"},
        });
        let mut settled = pending.clone();
        settled["decisionId"] = json!("dec:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        settled["state"] = json!({"state": "resolved_by_owner",
            "chosen_option_id": "keep", "resolved_at_ms": 15000});

        let view = dispatch(
            "pending_decisions",
            &json!({
                "decisions": {"dec:aa": pending, "dec:bb": settled},
                "now_ms": 15000,
            }),
        )
        .expect("projection");
        assert_eq!(view["decisions"].as_array().unwrap().len(), 1);
        assert_eq!(
            view["decisions"][0]["decisionId"],
            json!("dec:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(view["facts"][0]["fact"], json!("decision"));

        // The same store after the TTL elapses projects nothing.
        let expired = dispatch(
            "pending_decisions",
            &json!({
                "decisions": {"dec:aa": pending},
                "now_ms": 20000,
            }),
        )
        .expect("expired projection");
        assert_eq!(expired["decisions"], json!([]));
        assert_eq!(expired["facts"], json!([]));
    }
}

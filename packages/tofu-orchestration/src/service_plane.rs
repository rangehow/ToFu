//! Pure-Rust service, store, contract, composer, replay, outcome, and
//! native-flow helper plane (`composer.py`, `definition_service.py`,
//! `store.py`, `outcome_domain.py`, `durable_projection.py`,
//! `mutation_operations.py`, `mutation_payload_fields.py`,
//! `run_mutation_service.py`, `run_replay_result.py`,
//! `browser_endpoint_contract.py`, `runtime_event_sink.py`, `native_flow.py`).

use std::cmp::Reverse;

use serde_json::{json, Map, Value};

use crate::contracts::definition_entry_summary;
use crate::events::{is_durable_event, live_event_projection};
use crate::graph::layout_definition_in_place;
use crate::lifecycle::{
    is_terminal_run_status, MUTATION_ACTION_ABORT_RUN, MUTATION_CONFLICT, MUTATION_NOT_FOUND,
    MUTATION_TERMINAL, OUTCOME_FORMAT,
};
use crate::specs::SCHEMA_ID;
use crate::validation::validate_definition;

// ── Composer finalizer (composer.py) ────────────────────────────────────

pub fn composer_finalize(data: &Value, current: Option<&Value>) -> Value {
    let Some(obj) = data.as_object() else {
        return composer_failure("model did not return JSON", "");
    };
    let reply_raw = match obj.get("reply") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let reply: String = reply_raw.trim().chars().take(1000).collect();
    let Some(def_obj) = obj.get("definition").and_then(Value::as_object) else {
        return composer_failure("model JSON missing \"definition\"", &reply);
    };
    let mut defn = def_obj.clone();
    defn.insert("schema".into(), json!(SCHEMA_ID));
    let has_name = defn
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_name {
        let fallback = current
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Composed Flow");
        defn.insert("name".into(), json!(fallback));
    }
    let mut defn_val = Value::Object(defn);
    let verdict = validate_definition(&defn_val, 0, &Default::default());
    let ok = verdict.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if ok {
        layout_definition_in_place(&mut defn_val, 230, 150, 40, 30);
    }
    let final_reply = if !reply.is_empty() {
        reply
    } else if current.is_some_and(|c| !c.is_null()) {
        "Updated the graph.".to_string()
    } else {
        "Built a new graph.".to_string()
    };
    json!({
        "ok": ok,
        "reply": final_reply,
        "definition": defn_val,
        "validation": verdict,
        "error": if ok { Value::Null } else { json!("composed graph failed validation") },
    })
}

fn composer_failure(error: &str, reply: &str) -> Value {
    json!({
        "ok": false,
        "reply": reply,
        "definition": Value::Null,
        "validation": Value::Null,
        "error": error,
    })
}

// ── Definition summary sort & store mutation parsing ────────────────────

pub fn sort_definition_summaries(entries: &[Value]) -> Vec<Value> {
    let mut rows: Vec<Value> = entries
        .iter()
        .filter_map(|e| {
            let s = definition_entry_summary(e);
            if s.is_null() {
                None
            } else {
                Some(s)
            }
        })
        .collect();
    rows.sort_by_key(|item| {
        let updated = item
            .get("updatedAt")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let created = item
            .get("createdAt")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        (Reverse(updated), Reverse(created), id)
    });
    rows
}

pub fn parse_store_mutation_result(value: &Value) -> Result<Value, String> {
    let Some(obj) = value.as_object() else {
        return Err("orchestration definition mutation returned no result".to_string());
    };
    let entry = obj
        .get("entry")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let current_updated_at = obj
        .get("current_updated_at")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    Ok(json!({
        "entry": entry,
        "conflict": obj.get("conflict").and_then(Value::as_bool).unwrap_or(false),
        "current_updated_at": current_updated_at,
        "deleted": obj.get("deleted").and_then(Value::as_bool).unwrap_or(false),
    }))
}

// ── Outcome projection & durable finalization ───────────────────────────

pub fn outcome_details(outcome: &Value) -> Value {
    let empty = Map::new();
    let obj = outcome.as_object().unwrap_or(&empty);
    let category = obj
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("failure");
    let engine_status = obj
        .get("engine_status")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let lifecycle_status = obj
        .get("lifecycle_status")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let chat_status = obj
        .get("chat_status")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let stop_reason = obj.get("stop_reason").and_then(Value::as_str).unwrap_or("");
    let finish_reason = obj
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error = obj.get("error").and_then(Value::as_str).unwrap_or("");

    let runtime_error = if category == "incomplete" {
        stop_reason
    } else if category == "failure" {
        if !error.is_empty() {
            error
        } else if !stop_reason.is_empty() {
            stop_reason
        } else {
            "flow execution failed"
        }
    } else {
        ""
    };

    let as_dict = json!({
        "format": OUTCOME_FORMAT,
        "category": category,
        "engine_status": engine_status,
        "lifecycle_status": lifecycle_status,
        "chat_status": chat_status,
        "ok": ok,
        "stop_reason": stop_reason,
        "finish_reason": finish_reason,
        "error": error,
    });
    let event_fields = json!({
        "ok": ok,
        "stop_reason": stop_reason,
        "lifecycle_status": lifecycle_status,
        "outcome_category": category,
        "finish_reason": finish_reason,
        "outcome": as_dict,
    });
    let envelope_args = if runtime_error.is_empty() {
        Value::Null
    } else {
        let incomplete = category == "incomplete";
        json!({
            "kind": "generic",
            "message": if incomplete {
                "编排流程未完成\nOrchestration flow did not complete"
            } else {
                "编排流程执行失败\nOrchestration flow execution failed"
            },
            "detail": runtime_error,
            "context": "orchestration:execution",
            "source": "lib.orchestration.outcome_domain",
            "raw": runtime_error,
            "severity": if incomplete { "warning" } else { "error" },
            "retryable": false,
            "hint": if incomplete {
                "请查看运行轨迹和停止原因，调整输入或运行限制后重试。\nReview the trace and stop reason, then adjust the input or run limits before retrying."
            } else {
                "请查看运行轨迹和错误详情定位失败节点。\nReview the trace and error detail to locate the failed node."
            },
            "extensions": {"outcome": as_dict},
        })
    };

    json!({
        "runtime_error": runtime_error,
        "as_dict": as_dict,
        "event_fields": event_fields,
        "envelope_args": envelope_args,
    })
}

pub fn classify_durable_finalization(
    run_id: &str,
    transition_ok: bool,
    transition_reason: &str,
    transition_status: &str,
) -> Value {
    if transition_ok {
        return json!({"accepted": true, "abort_won": false, "error_msg": Value::Null});
    }
    if transition_reason == MUTATION_CONFLICT && transition_status == "aborted" {
        return json!({"accepted": false, "abort_won": true, "error_msg": Value::Null});
    }
    json!({
        "accepted": false,
        "abort_won": false,
        "error_msg": format!("failed to finalize durable orchestration run {run_id} ({transition_reason})"),
    })
}

// ── Mutation & Replay helpers ───────────────────────────────────────────

pub fn classify_runtime_abort(task_id: &str, aborted: bool, task: Option<&Value>) -> Value {
    if aborted {
        return json!({
            "ok": true,
            "reason": "",
            "run_status": "aborting",
            "action": MUTATION_ACTION_ABORT_RUN,
            "target_id": task_id,
        });
    }
    let Some(t) = task.and_then(Value::as_object) else {
        return json!({
            "ok": false,
            "reason": MUTATION_NOT_FOUND,
            "run_status": "",
            "action": MUTATION_ACTION_ABORT_RUN,
            "target_id": task_id,
        });
    };
    let status = t.get("status").and_then(Value::as_str).unwrap_or("");
    let reason = if is_terminal_run_status(status) {
        MUTATION_TERMINAL
    } else {
        MUTATION_CONFLICT
    };
    json!({
        "ok": false,
        "reason": reason,
        "run_status": status,
        "action": MUTATION_ACTION_ABORT_RUN,
        "target_id": task_id,
    })
}

pub fn plan_abort_continuation(events: &[Value], run_id: &str) -> Value {
    let has_cont = events.iter().any(|e| {
        e.get("continuation_claim")
            .is_some_and(|v| !v.is_null() && v != &json!(""))
            || e.get("continuation")
                .is_some_and(|v| !v.is_null() && v != &json!({}))
    });
    let last_claim = events.iter().rev().find_map(|e| {
        e.get("continuation_claim")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    });
    let runtime_id = match last_claim {
        Some(claim) => format!("continuation_{claim}"),
        None => run_id.to_string(),
    };
    json!({
        "has_continuations": has_cont,
        "runtime_id": runtime_id,
    })
}

const MUTATION_PAYLOAD_FIELD_SPECS: &[(&str, &str, &str)] = &[
    ("format", "format", "string"),
    ("ok", "ok", "boolean"),
    ("action", "action", "string"),
    ("reason", "reason", "string"),
    ("targetId", "target_id", "string"),
    ("resourceStatus", "resource_status", "string"),
    ("resourceTerminal", "resource_terminal", "nullable_boolean"),
    ("targetExists", "target_exists", "nullable_boolean"),
    ("retryable", "retryable", "boolean"),
    ("reconcileRequired", "reconcile_required", "boolean"),
];

pub fn mutation_payload_fields_table() -> Value {
    let specs: Vec<Value> = MUTATION_PAYLOAD_FIELD_SPECS
        .iter()
        .map(|(s, n, t)| json!([s, n, t]))
        .collect();
    let mut contract = Map::new();
    let mut names = Map::new();
    for &(sem, name, ftype) in MUTATION_PAYLOAD_FIELD_SPECS {
        contract.insert(sem.into(), json!({"name": name, "type": ftype}));
        names.insert(sem.into(), json!(name));
    }
    json!({
        "specs": specs,
        "contract": Value::Object(contract),
        "names": Value::Object(names),
    })
}

pub fn normalize_run_replay_cursor(cursor: &Value) -> i64 {
    let n = match cursor {
        Value::Number(v) => v.as_i64().unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    };
    n.max(0)
}

pub fn browser_request_contracts(
    endpoints: &Map<String, Value>,
    response_options: &Map<String, Value>,
    client_methods: &Map<String, Value>,
    required_fields: &Map<String, Value>,
    api_major: i64,
) -> Value {
    let mut resp_contracts = Map::new();
    for (name, option) in response_options {
        let req = required_fields
            .get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        resp_contracts.insert(
            name.clone(),
            json!({
                "optionName": option,
                "requiredFields": req,
            }),
        );
    }
    let prefix_to = format!("/api/v{api_major}/");
    let mut req_contracts = Map::new();
    for (name, ep) in endpoints {
        let mut contract = ep.as_object().cloned().unwrap_or_default();
        if let Some(route) = contract.get("route").and_then(Value::as_str) {
            contract.insert(
                "route".into(),
                json!(route.replacen("/api/v1/", &prefix_to, 1)),
            );
        }
        let resp_contract = contract
            .get("responseContract")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(methods) = client_methods.get(name).and_then(Value::as_array) {
            if methods.len() >= 2 {
                contract.insert("resultMethod".into(), methods[0].clone());
                contract.insert("directMethod".into(), methods[1].clone());
            }
        }
        if let Some(opt) = response_options.get(&resp_contract) {
            contract.insert("optionName".into(), opt.clone());
        }
        let req = required_fields
            .get(&resp_contract)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        contract.insert("responseRequiredFields".into(), Value::Array(req));
        req_contracts.insert(name.clone(), Value::Object(contract));
    }
    json!({
        "response_contracts": Value::Object(resp_contracts),
        "request_contracts": Value::Object(req_contracts),
    })
}

pub fn event_sink_plan(event: &Value, persist_deltas: bool, has_durable: bool) -> Value {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let live = live_event_projection(event);
    let durable = is_durable_event(event_type);
    json!({
        "live_event": live,
        "event_type": event_type,
        "should_persist": has_durable && (persist_deltas || durable),
    })
}

pub fn encode_native_graph_open(
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
    nodes: &Map<String, Value>,
    edges: &[Value],
) -> String {
    let node_list: Vec<Value> = nodes
        .iter()
        .map(|(name, node)| {
            json!({
                "id": name,
                "node_type": node.get("type").and_then(Value::as_str).unwrap_or(""),
                "kind": node.get("kind").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect();
    let edge_list: Vec<Value> = edges
        .iter()
        .map(|e| {
            json!([
                e.get("from").cloned().unwrap_or(Value::Null),
                e.get("to").cloned().unwrap_or(Value::Null),
            ])
        })
        .collect();
    let payload = json!({
        "owner_user_id": owner_user_id,
        "tenant_id": tenant_id,
        "task_id": task_id,
        "nodes": node_list,
        "edges": edge_list,
    });
    serde_json::to_string(&payload).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_finalize_stamps_schema_and_validates() {
        let bad = composer_finalize(&Value::Null, None);
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"], "model did not return JSON");

        let good = composer_finalize(
            &json!({
                "reply": "Done",
                "definition": {
                    "nodes": [
                        {"id": "s", "type": "control", "kind": "start"},
                        {"id": "w", "type": "role", "role": "worker", "params": {"objective": "do"}},
                        {"id": "e", "type": "control", "kind": "stop"},
                    ],
                    "edges": [{"from": "s", "to": "w"}, {"from": "w", "to": "e"}],
                },
            }),
            None,
        );
        assert_eq!(good["ok"], true);
        assert_eq!(good["definition"]["schema"], SCHEMA_ID);
        assert_eq!(good["definition"]["name"], "Composed Flow");
    }

    #[test]
    fn outcome_details_and_durable_finalization_match() {
        let det = outcome_details(&json!({
            "category": "incomplete",
            "engine_status": "completed",
            "lifecycle_status": "error",
            "chat_status": "done",
            "ok": false,
            "stop_reason": "max_iterations",
            "finish_reason": "incomplete",
            "error": "",
        }));
        assert_eq!(det["runtime_error"], "max_iterations");
        assert_eq!(det["envelope_args"]["severity"], "warning");

        let fin = classify_durable_finalization("r1", false, MUTATION_CONFLICT, "aborted");
        assert_eq!(fin["abort_won"], true);
    }

    #[test]
    fn abort_classification_and_mutation_fields() {
        let res = classify_runtime_abort("t1", false, Some(&json!({"status": "done"})));
        assert_eq!(res["reason"], MUTATION_TERMINAL);
        let tbl = mutation_payload_fields_table();
        assert_eq!(tbl["names"]["targetId"], "target_id");
    }
}

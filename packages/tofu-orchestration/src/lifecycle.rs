//! Terminal outcome model & classification, outcome projections/contracts,
//! mutation results/contracts/responses/endpoints, and durable run lifecycle
//! policy.

use serde_json::{json, Map, Value};

use crate::contracts::contract_snapshot_schema;
use crate::graph::project_definition_layout;
use crate::specs::py_str_repr;

pub const OUTCOME_FORMAT: &str = "tofu.orchestration.outcome/v1";
pub const MUTATION_FORMAT: &str = "tofu.orchestration.mutation/v1";

pub const OUTCOME_CATEGORIES: &[&str] = &["success", "incomplete", "failure", "aborted"];
pub const OUTCOME_FINAL_DISPLAY_CHARS: usize = 16000;
pub const OUTCOME_ERROR_DISPLAY_CHARS: usize = 4000;

pub const RUN_STATUS_ORDER: &[&str] = &["pending", "running", "paused", "done", "error", "aborted"];
pub const TERMINAL_RUN_STATUSES: &[&str] = &["done", "error", "aborted"];
pub const INITIAL_RUN_STATUS: &str = "pending";

pub const INCOMPLETE_STOP_REASONS: &[&str] = &[
    "aborted_mid_vu",
    "budget_exhausted",
    "max_iterations",
    "max_replans",
    "no_progress",
    "replan_exhausted",
    "stalled",
    "stuck",
    "superseded",
    "vu_blocked",
    "yielded_to_human",
];

pub const MUTATION_ACCEPTED: &str = "accepted";
pub const MUTATION_NOT_FOUND: &str = "not_found";
pub const MUTATION_TERMINAL: &str = "terminal";
pub const MUTATION_ACTIVE: &str = "active";
pub const MUTATION_CONFLICT: &str = "conflict";
pub const MUTATION_PERSISTENCE_FAILED: &str = "persistence_failed";
pub const MUTATION_TRANSPORT_FAILED: &str = "transport_failed";

pub const MUTATION_ACTION_ABORT_RUN: &str = "abort_run";
pub const MUTATION_ACTION_DELETE_RUN: &str = "delete_run";
pub const MUTATION_ACTION_APPROVE_GATE: &str = "approve_gate";
pub const MUTATION_ACTION_INPUT_GATE: &str = "input_gate";
pub const MUTATION_ACTION_TRANSITION_RUN: &str = "transition_run";

pub fn is_run_status(status: &str) -> bool {
    RUN_STATUS_ORDER.contains(&status)
}

pub fn is_terminal_run_status(status: &str) -> bool {
    TERMINAL_RUN_STATUSES.contains(&status)
}

pub fn is_incomplete_stop(reason: &str) -> bool {
    INCOMPLETE_STOP_REASONS.contains(&reason)
}

// ── TerminalOutcome (outcome_domain.py) ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalOutcome {
    pub category: String,
    pub engine_status: String,
    pub lifecycle_status: String,
    pub chat_status: String,
    pub ok: bool,
    pub stop_reason: String,
    pub finish_reason: String,
    pub error: String,
}

impl TerminalOutcome {
    pub fn runtime_error(&self) -> String {
        if self.category == "incomplete" {
            return self.stop_reason.clone();
        }
        if self.category == "failure" {
            if !self.error.is_empty() {
                return self.error.clone();
            }
            if !self.stop_reason.is_empty() {
                return self.stop_reason.clone();
            }
            return "flow execution failed".to_string();
        }
        String::new()
    }

    pub fn as_dict(&self) -> Value {
        json!({
            "format": OUTCOME_FORMAT,
            "category": self.category,
            "engine_status": self.engine_status,
            "lifecycle_status": self.lifecycle_status,
            "chat_status": self.chat_status,
            "ok": self.ok,
            "stop_reason": self.stop_reason,
            "finish_reason": self.finish_reason,
            "error": self.error,
        })
    }

    pub fn event_fields(&self) -> Value {
        json!({
            "ok": self.ok,
            "stop_reason": self.stop_reason,
            "lifecycle_status": self.lifecycle_status,
            "outcome_category": self.category,
            "finish_reason": self.finish_reason,
            "outcome": self.as_dict(),
        })
    }

    pub fn to_wire(&self) -> Value {
        json!({
            "category": self.category,
            "engine_status": self.engine_status,
            "lifecycle_status": self.lifecycle_status,
            "chat_status": self.chat_status,
            "ok": self.ok,
            "stop_reason": self.stop_reason,
            "finish_reason": self.finish_reason,
            "error": self.error,
        })
    }
}

fn make_outcome(
    category: &str,
    engine_status: &str,
    stop_reason: &str,
    error: &str,
) -> TerminalOutcome {
    match category {
        "success" => TerminalOutcome {
            category: "success".into(),
            engine_status: engine_status.into(),
            lifecycle_status: "done".into(),
            chat_status: "done".into(),
            ok: true,
            stop_reason: if stop_reason.is_empty() {
                "completed".into()
            } else {
                stop_reason.into()
            },
            finish_reason: "stop".into(),
            error: String::new(),
        },
        "incomplete" => TerminalOutcome {
            category: "incomplete".into(),
            engine_status: engine_status.into(),
            lifecycle_status: "error".into(),
            chat_status: "done".into(),
            ok: false,
            stop_reason: if stop_reason.is_empty() {
                "incomplete".into()
            } else {
                stop_reason.into()
            },
            finish_reason: "incomplete".into(),
            error: String::new(),
        },
        "aborted" => TerminalOutcome {
            category: "aborted".into(),
            engine_status: "aborted".into(),
            lifecycle_status: "aborted".into(),
            chat_status: "aborted".into(),
            ok: false,
            stop_reason: "aborted".into(),
            finish_reason: "aborted".into(),
            error: String::new(),
        },
        _ => TerminalOutcome {
            category: "failure".into(),
            engine_status: if engine_status.is_empty() {
                "failed".into()
            } else {
                engine_status.into()
            },
            lifecycle_status: "error".into(),
            chat_status: "error".into(),
            ok: false,
            stop_reason: if stop_reason.is_empty() {
                "failed".into()
            } else {
                stop_reason.into()
            },
            finish_reason: "error".into(),
            error: error.into(),
        },
    }
}

pub fn classify_terminal_outcome(
    engine_status: &str,
    error: &str,
    failure_kind: &str,
    reported_stop_reason: &str,
    reported_ok: Option<bool>,
    loop_exits: &[Value],
    node_failures: &[Value],
) -> TerminalOutcome {
    let status = if engine_status.is_empty() {
        "failed"
    } else {
        engine_status
    };

    if status == "aborted" || reported_stop_reason == "aborted" {
        return make_outcome("aborted", status, "aborted", "");
    }
    if status == "failed" || !failure_kind.is_empty() {
        let stable_reason = if !failure_kind.is_empty() {
            failure_kind
        } else if !reported_stop_reason.is_empty() {
            reported_stop_reason
        } else {
            "failed"
        };
        return make_outcome("failure", "failed", stable_reason, error);
    }

    if let Some(first) = node_failures.first() {
        let first_err = first
            .as_object()
            .and_then(|o| o.get("error"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(error);
        return make_outcome("failure", status, "node_failed", first_err);
    }

    for exit_record in loop_exits {
        let exit_reason = exit_record
            .as_object()
            .and_then(|o| o.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if is_incomplete_stop(exit_reason) {
            return make_outcome("incomplete", status, exit_reason, "");
        }
    }

    if is_incomplete_stop(reported_stop_reason) {
        return make_outcome("incomplete", status, reported_stop_reason, "");
    }

    if reported_ok == Some(false) {
        let r = if reported_stop_reason.is_empty() {
            "failed"
        } else {
            reported_stop_reason
        };
        return make_outcome("failure", status, r, error);
    }

    let r = if reported_stop_reason.is_empty() {
        "completed"
    } else {
        reported_stop_reason
    };
    make_outcome("success", status, r, "")
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn outcome_from_result(result: &Value, failure_kind: &str) -> TerminalOutcome {
    let empty_map = Map::new();
    let res_obj = result.as_object().unwrap_or(&empty_map);
    let embedded = res_obj
        .get("outcome")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let error_val = match embedded.get("error") {
        Some(v) if !v.is_null() && v.as_str() != Some("") => val_str(Some(v)),
        _ => val_str(res_obj.get("error")),
    };
    let engine_status = {
        let emb = val_str(embedded.get("engine_status"));
        if !emb.is_empty() {
            emb
        } else {
            let st = val_str(res_obj.get("status"));
            if !st.is_empty() {
                st
            } else {
                "failed".to_string()
            }
        }
    };
    let stop_reason = {
        let emb = val_str(embedded.get("stop_reason"));
        if !emb.is_empty() {
            emb
        } else {
            val_str(res_obj.get("stop_reason"))
        }
    };
    let reported_ok = embedded
        .get("ok")
        .and_then(Value::as_bool)
        .or_else(|| res_obj.get("ok").and_then(Value::as_bool));
    let loop_exits = res_obj
        .get("loop_exits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let node_failures = res_obj
        .get("node_failures")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    classify_terminal_outcome(
        &engine_status,
        &error_val,
        failure_kind,
        &stop_reason,
        reported_ok,
        loop_exits,
        node_failures,
    )
}

// ── Outcome projections (outcome_projection.py) ─────────────────────────

fn error_message(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(obj) = v.as_object() {
        for key in ["message", "detail", "error"] {
            if let Some(inner) = obj.get(key) {
                let text = val_str(Some(inner));
                if !text.is_empty() {
                    return text;
                }
            }
        }
        return String::new();
    }
    val_str(Some(v))
}

pub fn outcome_from_run_header(run: &Value) -> Option<TerminalOutcome> {
    let empty_map = Map::new();
    let obj = run.as_object().unwrap_or(&empty_map);
    let status = val_str(obj.get("status"));
    let terminal = obj
        .get("terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || is_terminal_run_status(&status);
    if !terminal {
        return None;
    }

    let error_value = obj.get("error");
    if let Some(embedded) = error_value
        .and_then(Value::as_object)
        .and_then(|e| e.get("outcome"))
        .filter(|v| v.is_object())
    {
        let synthesized = json!({
            "outcome": embedded,
            "error": error_message(error_value),
        });
        return Some(outcome_from_result(&synthesized, ""));
    }
    if status == "done" {
        return Some(classify_terminal_outcome(
            "completed",
            "",
            "",
            "",
            Some(true),
            &[],
            &[],
        ));
    }
    if status == "aborted" {
        return Some(classify_terminal_outcome(
            "aborted",
            "",
            "",
            "",
            None,
            &[],
            &[],
        ));
    }
    let detail = error_message(error_value);
    if is_incomplete_stop(&detail) {
        return Some(classify_terminal_outcome(
            "completed",
            "",
            "",
            &detail,
            Some(false),
            &[],
            &[],
        ));
    }
    Some(classify_terminal_outcome(
        "failed",
        &detail,
        "failed",
        "",
        None,
        &[],
        &[],
    ))
}

pub fn project_run_header_outcome(run: &Value) -> Value {
    if run.is_null() {
        return Value::Null;
    }
    let Some(obj) = run.as_object() else {
        return run.clone();
    };
    let mut projected = obj.clone();
    if let Some(defn) = projected.get("definition").filter(|v| v.is_object()) {
        let laid = project_definition_layout(defn);
        projected.insert("definition".into(), laid);
    }
    let proj_val = Value::Object(projected.clone());
    if let Some(terminal) = outcome_from_run_header(&proj_val) {
        projected.insert("outcome".into(), terminal.as_dict());
    }
    Value::Object(projected)
}

pub fn project_terminal_result(result: &Value, outcome: &TerminalOutcome) -> Value {
    let mut projected = result.as_object().cloned().unwrap_or_default();
    projected.insert("ok".into(), json!(outcome.ok));
    projected.insert("status".into(), json!(outcome.engine_status));
    projected.insert("stop_reason".into(), json!(outcome.stop_reason));
    projected.insert("outcome".into(), outcome.as_dict());
    Value::Object(projected)
}

pub fn failure_result_from_detail(detail: &str, failure_kind: &str) -> Value {
    let terminal = classify_terminal_outcome("failed", detail, failure_kind, "", None, &[], &[]);
    let base = json!({
        "final": "",
        "transcript": [],
        "trace": [],
        "loop_exits": [],
        "agents_run": 0,
        "artifacts": [],
        "error": detail,
    });
    project_terminal_result(&base, &terminal)
}

pub fn aborted_result(result: &Value) -> Value {
    let mut projected = result.as_object().cloned().unwrap_or_default();
    projected.insert("final".into(), json!(""));
    projected.shift_remove("error");
    let terminal = classify_terminal_outcome("aborted", "", "", "", None, &[], &[]);
    project_terminal_result(&Value::Object(projected), &terminal)
}

// ── Outcome contract & schema (outcome_contract.py) ─────────────────────

pub fn outcome_contract() -> Value {
    json!({
        "format": OUTCOME_FORMAT,
        "categories": OUTCOME_CATEGORIES,
        "engineStatuses": ["completed", "failed", "aborted"],
        "lifecycleStatuses": TERMINAL_RUN_STATUSES,
        "chatStatuses": ["done", "error", "aborted"],
        "finishReasons": ["stop", "incomplete", "error", "aborted"],
        "incompleteStopReasons": INCOMPLETE_STOP_REASONS,
        "displayLimits": {
            "final": OUTCOME_FINAL_DISPLAY_CHARS,
            "error": OUTCOME_ERROR_DISPLAY_CHARS,
        },
    })
}

pub fn outcome_contract_schema() -> Value {
    contract_snapshot_schema(&outcome_contract(), &[])
}

pub fn outcome_payload_schema() -> Value {
    let contract = outcome_contract();
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "format", "category", "engine_status", "lifecycle_status",
            "chat_status", "ok", "stop_reason", "finish_reason", "error",
        ],
        "properties": {
            "format": {"type": "string", "enum": [contract["format"]]},
            "category": {"type": "string", "enum": contract["categories"]},
            "engine_status": {"type": "string", "enum": contract["engineStatuses"]},
            "lifecycle_status": {"type": "string", "enum": contract["lifecycleStatuses"]},
            "chat_status": {"type": "string", "enum": contract["chatStatuses"]},
            "ok": {"type": "boolean"},
            "stop_reason": {"type": "string"},
            "finish_reason": {"type": "string", "enum": contract["finishReasons"]},
            "error": {"type": "string"},
        },
    })
}

// ── Mutation payload fields, result, response, contract, endpoints ──────

pub const MUTATION_PAYLOAD_FIELD_SPECS: &[(&str, &str, &str)] = &[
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

pub fn mutation_payload_field_names() -> Map<String, Value> {
    let mut map = Map::new();
    for &(semantic, wire_name, _) in MUTATION_PAYLOAD_FIELD_SPECS {
        map.insert(semantic.into(), json!(wire_name));
    }
    map
}

pub fn mutation_payload_field_contract() -> Value {
    let mut map = Map::new();
    for &(semantic, wire_name, ftype) in MUTATION_PAYLOAD_FIELD_SPECS {
        map.insert(semantic.into(), json!({"name": wire_name, "type": ftype}));
    }
    Value::Object(map)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationResult {
    pub ok: bool,
    pub reason: String,
    pub run_status: String,
    pub action: String,
    pub target_id: String,
}

impl MutationResult {
    pub fn canonical_reason(&self) -> &str {
        if self.ok {
            MUTATION_ACCEPTED
        } else if self.reason.is_empty() {
            MUTATION_CONFLICT
        } else {
            &self.reason
        }
    }

    pub fn retryable(&self) -> bool {
        !self.ok && self.canonical_reason() == MUTATION_PERSISTENCE_FAILED
    }

    pub fn reconcile_required(&self) -> bool {
        !self.ok
    }

    pub fn target_exists(&self) -> Option<bool> {
        let reason = self.canonical_reason();
        match self.action.as_str() {
            MUTATION_ACTION_APPROVE_GATE | MUTATION_ACTION_INPUT_GATE => {
                if self.ok || reason == MUTATION_NOT_FOUND {
                    Some(false)
                } else {
                    None
                }
            }
            MUTATION_ACTION_DELETE_RUN => {
                if self.ok || reason == MUTATION_NOT_FOUND {
                    Some(false)
                } else if reason == MUTATION_ACTIVE {
                    Some(true)
                } else {
                    None
                }
            }
            MUTATION_ACTION_ABORT_RUN | MUTATION_ACTION_TRANSITION_RUN => {
                Some(reason != MUTATION_NOT_FOUND)
            }
            _ => None,
        }
    }

    pub fn resource_terminal(&self) -> Option<bool> {
        if self.run_status.is_empty() || !is_run_status(&self.run_status) {
            return None;
        }
        Some(is_terminal_run_status(&self.run_status))
    }

    pub fn payload(&self) -> Value {
        let mut map = Map::new();
        map.insert("format".into(), json!(MUTATION_FORMAT));
        map.insert("ok".into(), json!(self.ok));
        map.insert("action".into(), json!(self.action));
        map.insert("reason".into(), json!(self.canonical_reason()));
        map.insert("target_id".into(), json!(self.target_id));
        map.insert("resource_status".into(), json!(self.run_status));
        map.insert("resource_terminal".into(), json!(self.resource_terminal()));
        map.insert("target_exists".into(), json!(self.target_exists()));
        map.insert("retryable".into(), json!(self.retryable()));
        map.insert(
            "reconcile_required".into(),
            json!(self.reconcile_required()),
        );
        Value::Object(map)
    }

    pub fn to_wire(&self) -> Value {
        json!({
            "ok": self.ok,
            "reason": self.reason,
            "run_status": self.run_status,
            "action": self.action,
            "target_id": self.target_id,
        })
    }
}

pub fn mutation_reason_http_status(reason: &str) -> u16 {
    match reason {
        MUTATION_NOT_FOUND => 404,
        MUTATION_TERMINAL | MUTATION_ACTIVE | MUTATION_CONFLICT => 409,
        MUTATION_PERSISTENCE_FAILED => 500,
        _ => 409,
    }
}

pub fn mutation_http_status(result: &MutationResult) -> u16 {
    if result.ok {
        200
    } else {
        mutation_reason_http_status(result.canonical_reason())
    }
}

pub fn mutation_error_message(result: &MutationResult) -> &'static str {
    if result.ok {
        return "";
    }
    match (result.action.as_str(), result.canonical_reason()) {
        (MUTATION_ACTION_ABORT_RUN, MUTATION_NOT_FOUND) => "Run not found",
        (MUTATION_ACTION_ABORT_RUN, MUTATION_TERMINAL) => "Run is already terminal",
        (MUTATION_ACTION_ABORT_RUN, MUTATION_CONFLICT) => {
            "Run status changed before abort could be recorded"
        }
        (MUTATION_ACTION_ABORT_RUN, MUTATION_PERSISTENCE_FAILED) => {
            "Failed to record orchestration run abort"
        }
        (MUTATION_ACTION_DELETE_RUN, MUTATION_NOT_FOUND) => "Run not found",
        (MUTATION_ACTION_DELETE_RUN, MUTATION_ACTIVE) => {
            "Active run must be aborted before deletion"
        }
        (MUTATION_ACTION_DELETE_RUN, MUTATION_PERSISTENCE_FAILED) => {
            "Failed to delete orchestration run"
        }
        (MUTATION_ACTION_APPROVE_GATE, MUTATION_NOT_FOUND) => {
            "Approval request not found or expired"
        }
        (MUTATION_ACTION_INPUT_GATE, MUTATION_NOT_FOUND) => "Input request not found or expired",
        _ => "Orchestration state changed before the action completed",
    }
}

pub fn mutation_response(result: &MutationResult) -> (Value, u16) {
    let mut payload = Map::new();
    payload.insert("ok".into(), json!(result.ok));
    payload.insert("mutation".into(), result.payload());
    if !result.ok {
        payload.insert("error".into(), json!(mutation_error_message(result)));
    }
    (Value::Object(payload), mutation_http_status(result))
}

pub fn mutation_contract() -> Value {
    let reasons = [
        MUTATION_ACCEPTED,
        MUTATION_NOT_FOUND,
        MUTATION_TERMINAL,
        MUTATION_ACTIVE,
        MUTATION_CONFLICT,
        MUTATION_PERSISTENCE_FAILED,
    ];
    let mut http_by_reason = Map::new();
    for reason in reasons {
        let code = if reason == MUTATION_ACCEPTED {
            200
        } else {
            mutation_reason_http_status(reason)
        };
        http_by_reason.insert(reason.into(), json!(code));
    }
    let mut client_retryable = vec![MUTATION_PERSISTENCE_FAILED, MUTATION_TRANSPORT_FAILED];
    client_retryable.sort_unstable();
    json!({
        "format": MUTATION_FORMAT,
        "actions": [
            MUTATION_ACTION_ABORT_RUN,
            MUTATION_ACTION_DELETE_RUN,
            MUTATION_ACTION_APPROVE_GATE,
            MUTATION_ACTION_INPUT_GATE,
            MUTATION_ACTION_TRANSITION_RUN,
        ],
        "reasons": reasons,
        "retryableReasons": [MUTATION_PERSISTENCE_FAILED],
        "transportFailureReason": MUTATION_TRANSPORT_FAILED,
        "clientRetryableReasons": client_retryable,
        "httpStatusByReason": Value::Object(http_by_reason),
        "reconcileField": "reconcile_required",
        "targetExistsField": "target_exists",
        "resourceTerminalField": "resource_terminal",
        "payloadFields": mutation_payload_field_contract(),
    })
}

pub fn mutation_contract_schema() -> Value {
    contract_snapshot_schema(&mutation_contract(), &[])
}

pub fn mutation_payload_schema(action: Option<&str>, reasons: Option<&[String]>) -> Value {
    let contract = mutation_contract();
    let actions: Value = match action {
        Some(a) if !a.is_empty() => json!([a]),
        _ => contract["actions"].clone(),
    };
    let reason_values: Value = match reasons {
        Some(rs) if !rs.is_empty() => json!(rs),
        _ => contract["reasons"].clone(),
    };
    let mut properties = Map::new();
    let mut required: Vec<String> = Vec::new();
    for &(semantic, wire_name, ftype) in MUTATION_PAYLOAD_FIELD_SPECS {
        required.push(wire_name.to_string());
        let mut prop = Map::new();
        if ftype == "nullable_boolean" {
            prop.insert("type".into(), json!(["boolean", "null"]));
        } else {
            prop.insert("type".into(), json!(ftype));
        }
        match semantic {
            "format" => {
                prop.insert("enum".into(), json!([MUTATION_FORMAT]));
            }
            "action" => {
                prop.insert("enum".into(), actions.clone());
            }
            "reason" => {
                prop.insert("enum".into(), reason_values.clone());
            }
            _ => {}
        }
        properties.insert(wire_name.into(), Value::Object(prop));
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": Value::Object(properties),
    })
}

pub fn mutation_response_schema(action: &str, reasons: &[String]) -> Value {
    let accepted = reasons.len() == 1 && reasons[0] == MUTATION_ACCEPTED;
    let mut req = vec!["ok", "mutation"];
    if !accepted {
        req.push("error");
    }
    json!({
        "type": "object",
        "required": req,
        "properties": {
            "ok": {"type": "boolean", "const": accepted},
            "request_id": {"type": "string"},
            "mutation": mutation_payload_schema(Some(action), Some(reasons)),
            "error": {"type": ["string", "object"]},
        },
    })
}

pub fn mutation_endpoint_contracts_map() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "human-approve".into(),
        json!({
            "action": MUTATION_ACTION_APPROVE_GATE,
            "outcomes": [[MUTATION_ACCEPTED], [MUTATION_NOT_FOUND]],
            "badRequest": true,
        }),
    );
    map.insert(
        "human-input".into(),
        json!({
            "action": MUTATION_ACTION_INPUT_GATE,
            "outcomes": [[MUTATION_ACCEPTED], [MUTATION_NOT_FOUND]],
            "badRequest": true,
        }),
    );
    map.insert(
        "task-abort".into(),
        json!({
            "action": MUTATION_ACTION_ABORT_RUN,
            "outcomes": [
                [MUTATION_ACCEPTED],
                [MUTATION_NOT_FOUND],
                [MUTATION_TERMINAL, MUTATION_CONFLICT],
                [MUTATION_PERSISTENCE_FAILED],
            ],
        }),
    );
    map.insert(
        "task-remove".into(),
        json!({
            "action": MUTATION_ACTION_DELETE_RUN,
            "outcomes": [
                [MUTATION_ACCEPTED],
                [MUTATION_NOT_FOUND],
                [MUTATION_ACTIVE],
                [MUTATION_PERSISTENCE_FAILED],
            ],
        }),
    );
    map.insert(
        "run-abort".into(),
        json!({
            "action": MUTATION_ACTION_ABORT_RUN,
            "outcomes": [
                [MUTATION_ACCEPTED],
                [MUTATION_NOT_FOUND],
                [MUTATION_TERMINAL, MUTATION_CONFLICT],
            ],
        }),
    );
    map
}

pub fn mutation_endpoint_contract(endpoint: &str) -> Result<Value, String> {
    mutation_endpoint_contracts_map()
        .get(endpoint)
        .cloned()
        .ok_or_else(|| format!("unknown orchestration mutation {}", py_str_repr(endpoint)))
}

// ── Durable run lifecycle policy (run_lifecycle_policy.py) ──────────────

#[derive(Debug, Clone)]
pub struct RunLifecycle {
    pub status: String,
    pub terminal: bool,
}

impl RunLifecycle {
    pub fn from_run(run: &Value) -> Self {
        let obj = run.as_object();
        let status = obj
            .and_then(|o| o.get("status"))
            .map(|v| val_str(Some(v)))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| INITIAL_RUN_STATUS.to_string());
        let explicit_terminal = obj
            .and_then(|o| o.get("terminal"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let terminal = explicit_terminal || is_terminal_run_status(&status);
        Self { status, terminal }
    }
}

fn mk_mut(ok: bool, action: &str, run_id: &str, reason: &str, status: &str) -> MutationResult {
    MutationResult {
        ok,
        reason: reason.to_string(),
        run_status: status.to_string(),
        action: action.to_string(),
        target_id: run_id.to_string(),
    }
}

pub fn classify_transition(
    run_id: &str,
    requested_status: &str,
    committed: bool,
    current: Option<&Value>,
    final_val: Option<&Value>,
    error_val: Option<&Value>,
) -> MutationResult {
    let action = MUTATION_ACTION_TRANSITION_RUN;
    if committed {
        return mk_mut(true, action, run_id, "", requested_status);
    }
    let Some(curr) = current.filter(|v| !v.is_null()) else {
        return mk_mut(false, action, run_id, MUTATION_NOT_FOUND, "");
    };
    let lifecycle = RunLifecycle::from_run(curr);
    if lifecycle.terminal {
        if lifecycle.status != requested_status {
            return mk_mut(false, action, run_id, MUTATION_CONFLICT, &lifecycle.status);
        }
        let final_matches = match final_val {
            None | Some(Value::Null) => true,
            Some(f) => curr.get("final") == Some(f),
        };
        let error_matches = match error_val {
            None | Some(Value::Null) => true,
            Some(e) => curr.get("error") == Some(e),
        };
        if final_matches && error_matches {
            return mk_mut(true, action, run_id, "", &lifecycle.status);
        }
    }
    mk_mut(
        false,
        action,
        run_id,
        MUTATION_PERSISTENCE_FAILED,
        &lifecycle.status,
    )
}

pub fn abort_precondition(run_id: &str, current: Option<&Value>) -> Option<MutationResult> {
    let action = MUTATION_ACTION_ABORT_RUN;
    let Some(curr) = current.filter(|v| !v.is_null()) else {
        return Some(mk_mut(false, action, run_id, MUTATION_NOT_FOUND, ""));
    };
    let lifecycle = RunLifecycle::from_run(curr);
    if lifecycle.terminal {
        return Some(mk_mut(
            false,
            action,
            run_id,
            MUTATION_TERMINAL,
            &lifecycle.status,
        ));
    }
    None
}

pub fn abort_runtime_conflict(run_id: &str, current: &Value) -> MutationResult {
    let lifecycle = RunLifecycle::from_run(current);
    mk_mut(
        false,
        MUTATION_ACTION_ABORT_RUN,
        run_id,
        MUTATION_CONFLICT,
        &lifecycle.status,
    )
}

pub fn classify_abort_transition(
    run_id: &str,
    previous: &Value,
    transition: &MutationResult,
) -> MutationResult {
    if transition.reason == MUTATION_NOT_FOUND {
        let lifecycle = RunLifecycle::from_run(previous);
        return mk_mut(
            false,
            MUTATION_ACTION_ABORT_RUN,
            run_id,
            MUTATION_PERSISTENCE_FAILED,
            &lifecycle.status,
        );
    }
    MutationResult {
        ok: transition.ok,
        reason: transition.reason.clone(),
        run_status: transition.run_status.clone(),
        action: MUTATION_ACTION_ABORT_RUN.to_string(),
        target_id: if run_id.is_empty() {
            transition.target_id.clone()
        } else {
            run_id.to_string()
        },
    }
}

pub fn delete_precondition(run_id: &str, current: Option<&Value>) -> Option<MutationResult> {
    let action = MUTATION_ACTION_DELETE_RUN;
    let Some(curr) = current.filter(|v| !v.is_null()) else {
        return Some(mk_mut(false, action, run_id, MUTATION_NOT_FOUND, ""));
    };
    let lifecycle = RunLifecycle::from_run(curr);
    if !lifecycle.terminal {
        return Some(mk_mut(
            false,
            action,
            run_id,
            MUTATION_ACTIVE,
            &lifecycle.status,
        ));
    }
    None
}

pub fn classify_delete_commit(run_id: &str, current: &Value, deleted: bool) -> MutationResult {
    let lifecycle = RunLifecycle::from_run(current);
    mk_mut(
        deleted,
        MUTATION_ACTION_DELETE_RUN,
        run_id,
        if deleted {
            ""
        } else {
            MUTATION_PERSISTENCE_FAILED
        },
        &lifecycle.status,
    )
}

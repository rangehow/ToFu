//! Owner-addressed execution accounting (Design Principle 3: zero capacity caps),
//! progress beacon liveness engine, child execution budget planning, spawn tool
//! argument/handle/error builders, config snapshots, checkpoint marker/append
//! planning, and tool-event projection.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::contracts::swarm_archive_result;
use crate::messages::message_recovery_action;
use crate::presentation::{
    SWARM_TOOL_ARGS_BRIEF_CHARS, SWARM_TOOL_TIMELINE_DETAIL_CHARS, SWARM_TOOL_TIMELINE_ROW_LIMIT,
};

const SWARM_CHECKPOINT_MARKER_RESULT_FIELDS: &[&str] = &[
    "actuals_complete",
    "checkpoint_phase",
    "completion_tokens",
    "cost_usd",
    "elapsed_seconds",
    "prompt_tokens",
    "rounds_used",
    "total_tokens",
];
const SWARM_CHECKPOINT_MARKER_TEXT_CHARACTERS: usize = 64;

const PRESENCE_EDIT_ACTIONS: &[(&str, &str)] = &[
    ("write_file", "written"),
    ("edit_file", "edited"),
    ("apply_diff", "patched"),
    ("apply_diffs", "patched"),
    ("insert_content", "inserted"),
    ("insert_contents", "inserted"),
];

const PERSIST_CFG_KEYS: &[&str] = &[
    "searchMode",
    "search_mode",
    "searchEnabled",
    "fetchEnabled",
    "codeExecEnabled",
    "browserEnabled",
    "desktopEnabled",
    "imageGenEnabled",
    "humanGuidanceEnabled",
    "schedulerEnabled",
    "memoryEnabled",
    "max_parallel",
    "max_retries",
];

/// Demand-driven, uncapped owner-addressed execution accounting.
///
/// Strictly adheres to Design Principle 3 ("hardware never limits work"):
/// `capacity` and `waiter_capacity` are always 0 (unlimited); no permit or
/// waiter queue ever refuses or queues authorized child work.
#[derive(Debug, Default)]
pub struct ExecutionAccountingEngine {
    active_by_owner: HashMap<String, usize>,
    active: usize,
    accepted: usize,
    cancelled: usize,
    peak_active: usize,
}

impl ExecutionAccountingEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_cancelled(&mut self) {
        self.cancelled += 1;
    }

    pub fn acquire(&mut self, owner_key: String) {
        self.active += 1;
        self.accepted += 1;
        *self.active_by_owner.entry(owner_key).or_insert(0) += 1;
        if self.active > self.peak_active {
            self.peak_active = self.active;
        }
    }

    pub fn release(&mut self, owner_key: &str) -> Result<(), String> {
        let count = self.active_by_owner.get(owner_key).copied().unwrap_or(0);
        if count == 0 {
            return Err("swarm execution released by non-owner".to_owned());
        }
        if count == 1 {
            self.active_by_owner.remove(owner_key);
        } else {
            self.active_by_owner.insert(owner_key.to_owned(), count - 1);
        }
        self.active = self.active.saturating_sub(1);
        Ok(())
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "capacity": 0,
            "waiterCapacity": 0,
            "active": self.active,
            "activeOwners": self.active_by_owner.len(),
            "waiting": 0,
            "waitingOwners": 0,
            "accepted": self.accepted,
            "rejected": 0,
            "cancelled": self.cancelled,
            "peakActive": self.peak_active,
            "peakWaiting": 0,
        })
    }
}

/// Stateful per-session liveness beacon core (`lib/swarm/liveness.py`).
#[derive(Debug)]
pub struct ProgressBeaconState {
    last: HashMap<String, f64>,
    notes: HashMap<String, String>,
    persistence_waits: HashMap<String, HashSet<String>>,
    stall_timeout: f64,
}

impl ProgressBeaconState {
    pub fn new(stall_timeout: f64) -> Self {
        Self {
            last: HashMap::new(),
            notes: HashMap::new(),
            persistence_waits: HashMap::new(),
            stall_timeout,
        }
    }

    pub fn touch(&mut self, agent_id: &str, note: &str, now: f64) {
        if agent_id.is_empty() {
            return;
        }
        self.last.insert(agent_id.to_owned(), now);
        if !note.is_empty() {
            self.notes.insert(agent_id.to_owned(), note.to_owned());
        }
    }

    pub fn begin_persistence_wait(&mut self, agent_id: &str, token: &str, now: f64) {
        self.last.entry(agent_id.to_owned()).or_insert(now);
        self.persistence_waits
            .entry(agent_id.to_owned())
            .or_default()
            .insert(token.to_owned());
    }

    pub fn end_persistence_wait(
        &mut self,
        agent_id: &str,
        token: &str,
        acknowledged: bool,
        now: f64,
    ) {
        if let Some(waits) = self.persistence_waits.get_mut(agent_id) {
            waits.remove(token);
            if waits.is_empty() {
                self.persistence_waits.remove(agent_id);
            }
        }
        if acknowledged && self.last.contains_key(agent_id) {
            self.last.insert(agent_id.to_owned(), now);
            self.notes
                .insert(agent_id.to_owned(), "storage_ack".to_owned());
        }
    }

    pub fn ensure_tracked(&mut self, agent_id: &str, now: f64) {
        if !agent_id.is_empty() {
            self.last.entry(agent_id.to_owned()).or_insert(now);
        }
    }

    pub fn mark_settled(&mut self, agent_id: &str, now: f64) {
        if self.last.contains_key(agent_id) {
            self.last.insert(agent_id.to_owned(), now);
            self.notes
                .insert(agent_id.to_owned(), "invocation_settled".to_owned());
        }
    }

    pub fn forget(&mut self, agent_id: &str) {
        self.last.remove(agent_id);
        self.notes.remove(agent_id);
        self.persistence_waits.remove(agent_id);
    }

    pub fn tracked_agents(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.last.keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn snapshot_rows(&self, agent_id: Option<&str>) -> Value {
        let ids: Vec<&String> = match agent_id {
            Some(aid) => self.last.keys().filter(|k| k.as_str() == aid).collect(),
            None => self.last.keys().collect(),
        };
        let rows: Vec<Value> = ids
            .into_iter()
            .map(|aid| {
                json!({
                    "agent_id": aid,
                    "last": self.last[aid],
                    "note": self.notes.get(aid).map(String::as_str).unwrap_or(""),
                    "waiting": self.persistence_waits.get(aid).map(|w| !w.is_empty()).unwrap_or(false),
                })
            })
            .collect();
        json!({
            "rows": rows,
            "stall_timeout": if self.stall_timeout.is_infinite() { Value::Null } else { json!(self.stall_timeout) },
        })
    }

    pub fn evaluate_judgements(
        &self,
        agent_id: Option<&str>,
        bound_verdicts: &HashMap<String, (bool, f64)>,
        frozen: bool,
        floor: f64,
        now: f64,
    ) -> Value {
        let ids: Vec<&String> = match agent_id {
            Some(aid) => self.last.keys().filter(|k| k.as_str() == aid).collect(),
            None => self.last.keys().collect(),
        };
        let mut judged: Vec<Value> = Vec::with_capacity(ids.len());
        let mut min_silent: Option<f64> = None;
        let mut all_stalled = !ids.is_empty();
        let mut stalled: Vec<(String, f64, String)> = Vec::new();

        for aid in ids {
            let last = self.last[aid];
            let note = self.notes.get(aid).cloned().unwrap_or_default();
            let waiting = self
                .persistence_waits
                .get(aid)
                .map(|w| !w.is_empty())
                .unwrap_or(false);
            let (raw_stalled, silent) = if let Some(&(st, sil)) = bound_verdicts.get(aid) {
                (st, sil)
            } else {
                let s = (now - last.max(floor)).max(0.0);
                (s >= self.stall_timeout, s)
            };
            let is_stalled = raw_stalled && !waiting && !frozen;
            if !is_stalled {
                all_stalled = false;
            } else {
                stalled.push((aid.clone(), silent, note.clone()));
            }
            min_silent = Some(match min_silent {
                Some(prev) => prev.min(silent),
                None => silent,
            });
            judged.push(json!([aid, is_stalled, silent, note]));
        }

        stalled.sort_by(|a, b| b.1.total_cmp(&a.1));
        let stalled_json: Vec<Value> = stalled
            .into_iter()
            .map(|(a, s, n)| json!([a, s, n]))
            .collect();

        json!({
            "judged": judged,
            "seconds_since_activity": min_silent.unwrap_or(0.0),
            "is_making_progress": !all_stalled,
            "stalled_agents": stalled_json,
            "tracked_count": self.last.len(),
        })
    }
}

/// Slice spawning task's remaining execution budget across one wave
/// (`integration/_tools.py:plan_child_execution_limits`).
#[allow(clippy::too_many_arguments)]
pub fn plan_child_execution_limits(
    max_tokens: Option<i64>,
    max_tool_calls: Option<i64>,
    deadline: Value,
    used_input: i64,
    used_output: i64,
    child_input: i64,
    child_output: i64,
    admitted_tools: i64,
    wave_size: i64,
) -> Value {
    if wave_size < 1 {
        return json!({"limits": Value::Null, "exhausted": Value::Null});
    }
    let remaining_tokens = max_tokens
        .map(|mt| (mt - (used_input + used_output) - (child_input + child_output)).max(0));
    let remaining_calls = max_tool_calls.map(|mc| (mc - admitted_tools).max(0));
    if remaining_tokens == Some(0) || remaining_calls == Some(0) {
        return json!({
            "limits": Value::Null,
            "exhausted": [remaining_tokens, remaining_calls],
        });
    }
    let per_tokens = remaining_tokens.map(|rt| (rt / wave_size).max(1));
    let per_calls = remaining_calls.map(|rc| rc / wave_size);
    json!({
        "limits": {
            "max_tokens": per_tokens,
            "max_tool_calls": per_calls,
            "deadline": deadline,
        },
        "exhausted": Value::Null,
    })
}

/// Format typed swarm tool error JSON string (`integration/_tools.py:_swarm_tool_error`).
pub fn swarm_tool_error(
    code: &str,
    retryable: bool,
    message: &str,
    next_action: &str,
    context: &Map<String, Value>,
) -> String {
    let eff_code = if code.is_empty() { "swarm_error" } else { code };
    let eff_action = if next_action.is_empty() {
        "Re-issue the call with corrected arguments."
    } else {
        next_action
    };
    let mut payload = json!({
        "status": "error",
        "code": eff_code,
        "retryable": retryable,
        "next_action": eff_action,
        "error": {
            "code": eff_code,
            "retryable": retryable,
            "next_action": eff_action,
            "message": message,
        }
    });
    let obj = payload.as_object_mut().unwrap();
    if !message.is_empty() {
        obj.insert("message".to_owned(), Value::String(message.to_owned()));
        obj.insert("summary".to_owned(), Value::String(message.to_owned()));
    }
    for (k, v) in context {
        obj.insert(k.clone(), v.clone());
    }
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
}

/// Build the accepted `spawn_agents` async launch handle (`integration/_tools.py:_spawn_launch_handle`).
#[allow(clippy::too_many_arguments)]
pub fn spawn_launch_handle(
    task_id: &str,
    swarm_run_id: &str,
    swarm_key: &str,
    is_followup: bool,
    orchestration: &Value,
    read_only_orchestration: bool,
    specs: &[Value],
    poll_wait_cap_s: i64,
    deduped_dropped: &[Value],
) -> Value {
    let orch_obj = if read_only_orchestration {
        let comp = orchestration
            .get("compositionMode")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prog = matches!(
            orchestration
                .get("programmaticCalling")
                .and_then(Value::as_str),
            Some("auto" | "on")
        );
        json!({
            "backend": "local_swarm",
            "mode": "read_only",
            "compositionMode": comp,
            "programmaticWorkers": prog,
        })
    } else {
        json!({
            "backend": "local_swarm",
            "mode": "standard",
        })
    };

    let agents: Vec<Value> = specs
        .iter()
        .map(|s| {
            json!({
                "id": s.get("id").cloned().unwrap_or(Value::Null),
                "role": s.get("role").cloned().unwrap_or_else(|| json!("general")),
                "objective": s.get("objective").cloned().unwrap_or_else(|| json!("")),
                "required_for_completion": s.get("required_for_completion").cloned().unwrap_or(Value::Bool(true)),
            })
        })
        .collect();

    let mut message = format!(
        "Launched {} agent(s) in the background. \
Continue with other work — completions arrive automatically \
as <swarm-update> user messages carrying the outcome. To wait, use \
poll(ids=[<returned agent ids>], wait_s={poll_wait_cap_s}); it \
returns as soon as an agent finishes. No-ID poll() is a snapshot, \
not a wait for all agents.",
        specs.len()
    );

    let mut handle = json!({
        "status": "async_launched",
        "swarm_id": task_id,
        "swarm_run_id": swarm_run_id,
        "swarm_key": swarm_key,
        "is_followup": is_followup,
        "orchestration": orch_obj,
        "agents": agents,
    });

    if !deduped_dropped.is_empty() {
        let dropped_items: Vec<Value> = deduped_dropped
            .iter()
            .map(|s| {
                let obj: String = s
                    .get("objective")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect();
                json!({
                    "id": s.get("id").cloned().unwrap_or(Value::Null),
                    "objective": obj,
                })
            })
            .collect();
        handle
            .as_object_mut()
            .unwrap()
            .insert("deduplicated".to_owned(), Value::Array(dropped_items));
        message.push_str(&format!(
            " Note: {} spec(s) were skipped because their objective duplicates an already-running or completed agent — see ``deduplicated`` field.",
            deduped_dropped.len()
        ));
    }

    handle
        .as_object_mut()
        .unwrap()
        .insert("message".to_owned(), Value::String(message));
    handle
}

/// Validate and normalize raw `agents_data` entries into `SubTaskSpec` dicts
/// (`integration/_tools.py:_handle_spawn_agents`).
pub fn normalize_spawn_specs(
    agents_data: &[Value],
    legacy_retry_override: Option<i64>,
    retry_ceiling: i64,
    retained_binding: Option<&Value>,
) -> Result<Vec<Value>, Value> {
    let mut specs = Vec::with_capacity(agents_data.len());
    for agent_def in agents_data {
        let Some(obj) = agent_def.as_object() else {
            return Err(json!({
                "code": "invalid_agent",
                "retryable": true,
                "message": "Every agents entry must be an object.",
                "next_action": "Make every agents entry an object."
            }));
        };
        let rfc = match obj.get("required_for_completion") {
            None => true,
            Some(Value::Bool(b)) => *b,
            _ => {
                return Err(json!({
                    "code": "invalid_agent",
                    "retryable": true,
                    "message": "required_for_completion must be boolean.",
                    "next_action": "Use true for required delivery or false for optional exploration."
                }));
            }
        };
        let objective = match obj.get("objective").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s.to_owned(),
            _ => {
                return Err(json!({
                    "code": "invalid_agent",
                    "retryable": true,
                    "message": "Every agent needs a non-empty objective or a template.",
                    "next_action": "Give each agent a self-contained objective, or reference a templates entry with template."
                }));
            }
        };
        let requested_retries: Option<i64> = match obj.get("max_retries") {
            Some(v) if !v.is_null() => v
                .as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok())),
            _ => legacy_retry_override,
        };
        let max_retries = requested_retries.map(|r| r.clamp(0, retry_ceiling));
        let explicit_tools: Vec<String> = match obj.get("tools").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .filter_map(|t| {
                    let s = match t {
                        Value::String(s) => s.trim().to_owned(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                })
                .take(64)
                .collect(),
            None => Vec::new(),
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string()[..8].to_owned());
        let model_override = obj
            .get("model_override")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_owned();
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("general")
            .to_owned();
        let context = obj
            .get("context")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let depends_on = obj.get("depends_on").cloned().unwrap_or_else(|| json!([]));
        let output_schema = obj.get("output_schema").cloned().unwrap_or(Value::Null);

        specs.push(json!({
            "required_for_completion": rfc,
            "role": role,
            "objective": objective,
            "context": context,
            "depends_on": depends_on,
            "id": id,
            "max_retries": max_retries,
            "model_override": model_override,
            "tools": explicit_tools,
            "output_schema": output_schema,
            "retained_agent_id": "",
            "retained_scope": "",
            "retained_run_id": "",
        }));
    }

    if let Some(binding) = retained_binding.and_then(Value::as_object) {
        let run_id = binding.get("run_id").and_then(Value::as_str).unwrap_or("");
        if specs.len() != 1 || specs[0].get("id").and_then(Value::as_str) != Some(run_id) {
            return Err(json!({
                "code": "retained_agent_binding",
                "retryable": false,
                "message": "Retained assignment requires one matching child run.",
                "next_action": "Inspect the retained agent before retrying."
            }));
        }
        let s0 = specs[0].as_object_mut().unwrap();
        s0.insert(
            "retained_agent_id".to_owned(),
            Value::String(
                binding
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
        s0.insert(
            "retained_scope".to_owned(),
            Value::String(
                binding
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
        s0.insert(
            "retained_run_id".to_owned(),
            Value::String(run_id.to_owned()),
        );
    }

    Ok(specs)
}

/// Config helpers (`integration/_config.py`).
pub fn env_truthy(raw: &str, default: bool) -> bool {
    if raw.is_empty() {
        return default;
    }
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn swarm_key_for(conv_id: Option<&str>, task_id: Option<&str>) -> String {
    if let Some(c) = conv_id {
        if !c.is_empty() {
            return c.to_owned();
        }
    }
    match task_id {
        Some(t) => t.to_owned(),
        None => "unknown".to_owned(),
    }
}

pub fn build_persist_config(
    cfg: &Value,
    model: &str,
    thinking_enabled: &Value,
    project_path: &str,
    parent_cfg: &Value,
    user_id: &Value,
    tool_catalog: Option<&Value>,
) -> Value {
    let mut clean_parent = Map::new();
    if let Some(p_obj) = parent_cfg.as_object() {
        for (k, v) in p_obj {
            if !matches!(
                k.as_str(),
                "_principalContext" | "_tool_env" | "_invocationEventSink" | "_executionBudget"
            ) {
                clean_parent.insert(k.clone(), v.clone());
            }
        }
    }
    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(model.to_owned()));
    out.insert("thinking_enabled".to_owned(), thinking_enabled.clone());
    out.insert(
        "project_path".to_owned(),
        Value::String(project_path.to_owned()),
    );
    out.insert("parent_cfg".to_owned(), Value::Object(clean_parent));
    out.insert("user_id".to_owned(), user_id.clone());
    if let Some(tc) = tool_catalog {
        if !tc.is_null() {
            out.insert("tool_catalog".to_owned(), tc.clone());
        }
    }
    if let Some(c_obj) = cfg.as_object() {
        for &k in PERSIST_CFG_KEYS {
            if let Some(v) = c_obj.get(k) {
                out.insert(k.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Validate task_id / agent_id log path components (`integration/_logs.py:_read_agent_log`).
pub fn validate_log_components(task_id: Option<&str>, agent_id: Option<&str>) -> bool {
    for comp in [task_id, agent_id] {
        let Some(s) = comp else {
            return false;
        };
        if s.is_empty()
            || s == "."
            || s == ".."
            || s.contains('/')
            || s.contains('\\')
            || s.contains('\0')
        {
            return false;
        }
    }
    true
}

/// Checkpoint marker computation (`agent.py:SubAgent._checkpoint_marker`).
pub fn checkpoint_marker(
    durable_messages: Option<&Value>,
    settled: Option<&Value>,
    result: &Value,
    messages: &Value,
) -> Option<Value> {
    let d_msgs = durable_messages?;
    let settled_val = settled?;
    let res_obj = result.as_object()?;
    let mut marker = Map::new();
    for &key in SWARM_CHECKPOINT_MARKER_RESULT_FIELDS {
        let val = res_obj.get(key)?;
        let scalar_ok = match val {
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
            Value::String(s) => s.chars().count() <= SWARM_CHECKPOINT_MARKER_TEXT_CHARACTERS,
            _ => false,
        };
        if !scalar_ok {
            return None;
        }
        marker.insert(key.to_owned(), val.clone());
    }
    let mut non_marker = Map::new();
    for (k, v) in res_obj {
        if !SWARM_CHECKPOINT_MARKER_RESULT_FIELDS.contains(&k.as_str()) {
            non_marker.insert(k.clone(), v.clone());
        }
    }
    if &Value::Object(non_marker) != settled_val {
        return None;
    }
    if messages == d_msgs {
        Some(Value::Object(marker))
    } else {
        None
    }
}

/// Compute appended suffix messages beyond durable base (`agent.py:SubAgent._appended_messages`).
pub fn appended_messages(
    durable_messages: Option<&Value>,
    base_checkpoint_id: &str,
    messages: &Value,
) -> Option<Vec<Value>> {
    if base_checkpoint_id.is_empty() {
        return None;
    }
    let base = durable_messages?.as_array()?;
    let live = messages.as_array()?;
    if live.len() < base.len() || &live[..base.len()] != base.as_slice() {
        return None;
    }
    Some(live[base.len()..].to_vec())
}

/// Extract presence edited path from tool arguments (`agent.py:SubAgent._presence_edited_path`).
pub fn presence_edited_path(fn_name: &str, args: &Value) -> (String, String) {
    let action = PRESENCE_EDIT_ACTIONS
        .iter()
        .find(|&&(k, _)| k == fn_name)
        .map(|&(_, a)| a);
    let Some(act) = action else {
        return (String::new(), String::new());
    };
    let mut rows: Vec<&Value> = vec![args];
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        rows.extend(edits.iter());
    }
    for row in rows {
        if let Some(p) = row
            .as_object()
            .and_then(|m| m.get("path"))
            .and_then(Value::as_str)
        {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return (trimmed.to_owned(), act.to_owned());
            }
        }
    }
    (String::new(), String::new())
}

/// Project one live tool event onto `tool_log` (`agent.py:SubAgent._project_tool_event`).
#[allow(clippy::too_many_arguments)]
pub fn project_tool_event(
    mut tool_log: Vec<Value>,
    mut tool_count: usize,
    child_id: &str,
    rounds_used: i64,
    model: &str,
    event: &Value,
    tool_result_has_error: bool,
    now_ms: i64,
) -> Value {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let round_num_val = event.get("roundNum").cloned().unwrap_or(json!(0));
    let raw_id = event
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match event.get("roundNum") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        });
    let rn_str = match &round_num_val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => "0".to_owned(),
    };
    let call_id = format!("{child_id}:{raw_id}:{rn_str}");

    let mut idx = tool_log
        .iter()
        .position(|r| r.get("tool_call_id").and_then(Value::as_str) == Some(call_id.as_str()));

    if idx.is_none() {
        if kind != "tool_start" {
            return json!({"matched": false});
        }
        tool_count += 1;
        let raw_args = event.get("query").and_then(Value::as_str).unwrap_or("");
        let args_brief: String = raw_args.chars().take(SWARM_TOOL_ARGS_BRIEF_CHARS).collect();
        let tool_name = event.get("toolName").and_then(Value::as_str).unwrap_or("");
        let t_start = event
            .get("tStart")
            .and_then(Value::as_i64)
            .filter(|&v| v != 0)
            .unwrap_or(now_ms);
        let mut entry = json!({
            "tool_call_id": call_id,
            "provider_tool_call_id": raw_id,
            "tool": tool_name,
            "round": rounds_used,
            "args_brief": args_brief,
            "args_brief_full_chars": raw_args.chars().count(),
            "status": "running",
            "preview": "",
            "error": "",
            "t_start": t_start,
        });
        if let Some(args_str) = event.get("toolArgs").and_then(Value::as_str) {
            if let Ok(parsed_args) = serde_json::from_str::<Value>(args_str) {
                if parsed_args.is_object() {
                    let (ep, _) = presence_edited_path(tool_name, &parsed_args);
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert("edited_path".to_owned(), Value::String(ep));
                }
            }
        }
        tool_log.push(entry);
        if tool_log.len() > SWARM_TOOL_TIMELINE_ROW_LIMIT {
            let drop_n = tool_log.len() - SWARM_TOOL_TIMELINE_ROW_LIMIT;
            tool_log.drain(0..drop_n);
        }
        idx = Some(tool_log.len() - 1);
    }

    let entry = tool_log[idx.unwrap()].as_object_mut().unwrap();
    if let Some(ref_obj) = event.get("inspectorRef").and_then(Value::as_object) {
        entry.insert("inspectorRef".to_owned(), Value::Object(ref_obj.clone()));
    }
    let tool_name = entry
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if kind == "tool_result" {
        let meta = crate::presentation::flow_structured_result_meta(
            &tool_name,
            event.get("results").unwrap_or(&Value::Null),
        );
        entry.insert("result_meta".to_owned(), meta);
    }

    let mut presence_edit: Option<(String, String)> = None;
    if kind == "tool_complete" {
        let ev_status = event.get("status").and_then(Value::as_str).unwrap_or("");
        let failed = event
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || tool_result_has_error
            || matches!(
                ev_status,
                "error" | "failed" | "rejected" | "cancelled" | "interrupted" | "skipped"
            );
        entry.insert(
            "status".to_owned(),
            Value::String(if failed { "failed" } else { "done" }.to_owned()),
        );
        let t_end = event.get("tEnd").and_then(Value::as_i64).unwrap_or(now_ms);
        let t_start = entry
            .get("t_start")
            .and_then(Value::as_i64)
            .unwrap_or(now_ms);
        let elapsed = ((t_end - t_start) as f64 / 1000.0).max(0.0);
        entry.insert("elapsed".to_owned(), json!(elapsed));

        let full = event
            .get("toolContent")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let field = if failed { "error" } else { "preview" };
        let visible: String = full
            .chars()
            .take(SWARM_TOOL_TIMELINE_DETAIL_CHARS)
            .collect();
        let full_chars = full.chars().count();
        let trunc = full_chars > visible.chars().count();
        entry.insert(field.to_owned(), Value::String(visible));
        entry.insert(format!("{field}_full_chars"), json!(full_chars));
        entry.insert(format!("{field}_truncated"), Value::Bool(trunc));
        if !failed {
            if let Some(ep) = entry
                .get("edited_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if let Some(&(_, act)) =
                    PRESENCE_EDIT_ACTIONS.iter().find(|&&(k, _)| k == tool_name)
                {
                    presence_edit = Some((ep.to_owned(), act.to_owned()));
                }
            }
        }
    }

    let args_brief = entry
        .get("args_brief")
        .and_then(Value::as_str)
        .unwrap_or("");
    let args_full = entry
        .get("args_brief_full_chars")
        .and_then(Value::as_u64)
        .unwrap_or(args_brief.chars().count() as u64) as usize;
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    let emit_kwargs = json!({
        "status": "running",
        "phase": "tool_use",
        "round_num": rounds_used,
        "callId": call_id,
        "toolName": tool_name,
        "model": model,
        "inspectorRef": entry.get("inspectorRef").cloned().unwrap_or(Value::Null),
        "argsBrief": args_brief,
        "callStatus": status,
        "argsBriefFullChars": args_full,
        "argsBriefTruncated": args_full > args_brief.chars().count(),
        "editedPath": if status == "done" { entry.get("edited_path").cloned().unwrap_or(Value::Null) } else { json!("") },
        "resultMeta": entry.get("result_meta").cloned().unwrap_or(Value::Null),
        "callElapsed": entry.get("elapsed").cloned().unwrap_or(json!(0)),
        "preview": entry.get("preview").cloned().unwrap_or_else(|| json!("")),
        "previewFullChars": entry.get("preview_full_chars").cloned().unwrap_or(json!(0)),
        "previewTruncated": entry.get("preview_truncated").cloned().unwrap_or(Value::Bool(false)),
        "error": entry.get("error").cloned().unwrap_or_else(|| json!("")),
        "errorFullChars": entry.get("error_full_chars").cloned().unwrap_or(json!(0)),
        "errorTruncated": entry.get("error_truncated").cloned().unwrap_or(Value::Bool(false)),
    });

    json!({
        "matched": true,
        "tool_log": tool_log,
        "tool_count": tool_count,
        "tool_name": tool_name,
        "emit_kwargs": emit_kwargs,
        "presence_edit": presence_edit,
    })
}

/// Validate `master.py:_retained_assignment_proxy` structural invariants.
pub fn validate_retained_assignment_context(
    context: &Value,
    spec_id: &str,
    retained_agent_id: &str,
    retained_run_id: &str,
) -> Result<(), String> {
    let Some(ctx) = context.as_object() else {
        return Err("Missing or unknown retained assignment execution authority".to_owned());
    };
    let schema = ctx.get("schema").and_then(Value::as_str).unwrap_or("");
    let is_v1 = schema == "tofu.retained-assignment-execution/v1";
    let is_v2 = schema == "tofu.retained-assignment-execution/v2";
    let thinking_ok = matches!(
        ctx.get("thinking_enabled"),
        None | Some(Value::Null) | Some(Value::Bool(_))
    );
    if !(is_v1 || is_v2)
        || !ctx.get("config").map(Value::is_object).unwrap_or(false)
        || !ctx.get("tools").map(Value::is_array).unwrap_or(false)
        || !ctx
            .get("execution_context")
            .map(Value::is_object)
            .unwrap_or(false)
        || !ctx.get("model").map(Value::is_string).unwrap_or(false)
        || !ctx
            .get("project_path")
            .map(Value::is_string)
            .unwrap_or(false)
        || !ctx
            .get("parent_task_id")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        || !ctx
            .get("transient_runtime")
            .map(Value::is_boolean)
            .unwrap_or(false)
        || !thinking_ok
    {
        return Err("Missing or unknown retained assignment execution authority".to_owned());
    }

    let exec_ctx = ctx["execution_context"].as_object().unwrap();
    let bad_exec_key = exec_ctx
        .keys()
        .any(|k| k != "_workspaceExecution" && k != "_workspaceRootPolicy");
    let expected_assign_id = match ctx.get("assignment_id") {
        Some(v) => v.as_str(),
        None if is_v1 => Some(retained_run_id),
        None => None,
    };
    let cfg = ctx["config"].as_object().unwrap();
    if bad_exec_key
        || expected_assign_id != Some(spec_id)
        || (!retained_agent_id.is_empty() && spec_id != retained_run_id)
        || cfg.get("model") != ctx.get("model")
        || cfg.get("projectPath") != ctx.get("project_path")
    {
        return Err("Invalid retained assignment execution authority".to_owned());
    }

    let tools = ctx["tools"].as_array().unwrap();
    let mut seen_names = HashSet::new();
    for t in tools {
        let Some(t_obj) = t.as_object() else {
            return Err("Invalid retained selected tool authority".to_owned());
        };
        let name = t_obj
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .or_else(|| t_obj.get("name").and_then(Value::as_str))
            .unwrap_or("");
        if name.is_empty() || !seen_names.insert(name.to_owned()) {
            return Err("Invalid retained selected tool authority".to_owned());
        }
    }
    if (is_v1 && cfg.get("_executableToolCatalog") != Some(&ctx["tools"]))
        || (is_v2 && cfg.contains_key("_executableToolCatalog"))
    {
        return Err("Invalid retained selected tool authority".to_owned());
    }

    Ok(())
}

fn parse_i64_loose(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Clamp `max_parallel` / `max_retries` and inspect read-only orchestration flag
/// (`integration/_tools.py:_handle_spawn_agents`).
pub fn normalize_spawn_limits(
    cfg: &Value,
    parallel_ceiling: i64,
    retry_ceiling: i64,
    orchestration: &Value,
) -> Value {
    let cfg_obj = cfg.as_object();
    let raw_parallel = cfg_obj.and_then(|m| m.get("max_parallel"));
    let configured_parallel = match raw_parallel {
        Some(Value::Null) | None => parallel_ceiling,
        Some(Value::Number(n)) if n.as_i64() == Some(0) => parallel_ceiling,
        Some(Value::String(s)) if s.is_empty() => parallel_ceiling,
        other => parse_i64_loose(other).unwrap_or(parallel_ceiling),
    };
    let raw_retries = cfg_obj.and_then(|m| m.get("max_retries"));
    let configured_retries = match raw_retries {
        Some(Value::Null) | None => retry_ceiling,
        other => parse_i64_loose(other).unwrap_or(retry_ceiling),
    };
    let legacy_retry_override = match raw_retries {
        Some(Value::Null) | None => None,
        other => parse_i64_loose(other),
    };
    let read_only = orchestration
        .get("multiAgent")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("read_only"))
        .unwrap_or(false);
    json!({
        "max_parallel": configured_parallel.clamp(1, parallel_ceiling.max(1)),
        "max_retries": configured_retries.clamp(0, retry_ceiling.max(0)),
        "legacy_retry_override": legacy_retry_override,
        "read_only_orchestration": read_only,
    })
}

/// Validate read-only vs standard authority compatibility when adding a wave to an active session.
pub fn check_existing_session_orchestration(
    read_only_orchestration: bool,
    existing_contract: &Value,
) -> Value {
    let existing_obj = existing_contract.as_object().cloned().unwrap_or_default();
    let existing_read_only = existing_obj
        .get("multiAgent")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("read_only"))
        .unwrap_or(false);
    if read_only_orchestration && !existing_read_only {
        let err_json = swarm_tool_error(
            "orchestration_session_mode_conflict",
            true,
            "An existing standard-authority swarm is still active for this conversation. Wait for it to settle before starting a read-only orchestration wave.",
            "Wait for the active standard-authority swarm to settle before starting a read-only orchestration wave.",
            &Map::new(),
        );
        return json!({"ok": false, "error_json": err_json});
    }
    if existing_read_only {
        return json!({
            "ok": true,
            "read_only_orchestration": true,
            "orchestration": Value::Object(existing_obj),
        });
    }
    json!({
        "ok": true,
        "read_only_orchestration": read_only_orchestration,
        "orchestration": Value::Null,
    })
}

/// Assemble `parent_cfg` for a newly spawned `MasterOrchestrator` (`integration/_tools.py`).
#[allow(clippy::too_many_arguments)]
pub fn build_spawn_parent_cfg(
    template_cfg: &Value,
    template_tools: &Value,
    continuation_source: &str,
    task_id: &str,
    task_meta: &Value,
    all_tool_names: &[String],
    cfg_browser_client_id: Option<&Value>,
    orchestration: &Value,
    read_only_orchestration: bool,
) -> Value {
    let mut parent_cfg = template_cfg.as_object().cloned().unwrap_or_default();
    parent_cfg.insert("_executableToolCatalog".to_owned(), template_tools.clone());
    parent_cfg.insert(
        "_swarmContinuationSource".to_owned(),
        Value::String(continuation_source.to_owned()),
    );
    let task_cfg = task_meta.get("config").and_then(Value::as_object);
    parent_cfg.insert(
        "_swarmParentTurnId".to_owned(),
        task_cfg
            .and_then(|c| c.get("_turnId"))
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    parent_cfg.insert(
        "_swarmParentAttemptId".to_owned(),
        task_cfg
            .and_then(|c| c.get("_attemptId"))
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    parent_cfg.insert(
        "_swarmParentTaskId".to_owned(),
        Value::String(task_id.to_owned()),
    );
    parent_cfg.insert("_swarmToolNames".to_owned(), json!(all_tool_names));
    let transient = task_meta
        .get("_transientRuntime")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || task_meta
            .get("_invocationStorageFree")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    parent_cfg.insert("_transientRuntime".to_owned(), Value::Bool(transient));

    if let Some(bcid) = task_cfg.and_then(|c| c.get("browserClientId")) {
        parent_cfg.insert("browserClientId".to_owned(), bcid.clone());
    } else if let Some(bcid) = cfg_browser_client_id {
        parent_cfg.insert("browserClientId".to_owned(), bcid.clone());
    }

    let has_req_ref = match task_meta.get("_requestedModelRef") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        _ => true,
    };
    if has_req_ref {
        parent_cfg.insert(
            "modelRef".to_owned(),
            task_meta["_requestedModelRef"].clone(),
        );
        let admitted_model = task_cfg
            .and_then(|c| c.get("model"))
            .filter(|v| !matches!(v, Value::Null) && v.as_str() != Some(""))
            .cloned()
            .or_else(|| task_meta.get("model").cloned())
            .unwrap_or_else(|| json!(""));
        parent_cfg.insert("model".to_owned(), admitted_model);
        if let Some(c) = task_cfg {
            for key in ["routing", "preferredProviderId"] {
                if let Some(v) = c.get(key) {
                    parent_cfg.insert(key.to_owned(), v.clone());
                }
            }
        }
        parent_cfg.remove("_pinned_provider_id");
    } else if let Some(pin) = task_meta
        .get("_pinned_provider_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        parent_cfg.insert("_pinned_provider_id".to_owned(), pin.clone());
    }

    if let Some(tid) = task_meta.get("_tenant_id").filter(|v| !v.is_null()) {
        parent_cfg.insert("_tenant_id".to_owned(), tid.clone());
    }
    if read_only_orchestration {
        parent_cfg.insert("_toolOrchestration".to_owned(), orchestration.clone());
    }
    Value::Object(parent_cfg)
}

/// Build the `swarm_phase:spawn_more` progress event (`integration/_tools.py`).
pub fn build_spawn_more_event(swarm_key: &str, accepted_specs: &[Value]) -> Value {
    let agents: Vec<Value> = accepted_specs
        .iter()
        .map(|s| {
            json!({
                "agentId": s.get("id").cloned().unwrap_or(Value::Null),
                "role": s.get("role").cloned().unwrap_or_else(|| json!("general")),
                "objective": s.get("objective").cloned().unwrap_or_else(|| json!("")),
                "required_for_completion": s.get("required_for_completion").cloned().unwrap_or(Value::Bool(true)),
                "depends_on": s.get("depends_on").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect();
    json!({
        "type": "swarm_phase",
        "phase": "spawn_more",
        "content": format!("🚀 Spawning {} more agent(s) (live)…", accepted_specs.len()),
        "swarmKey": swarm_key,
        "agents": agents,
    })
}

/// Normalize `await_agents` tool arguments (`integration/_tools.py:_handle_await_agents`).
pub fn parse_await_tool_args(fn_args: &Value, max_wait_s: f64) -> Value {
    let ids_in: Vec<String> = fn_args
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let mode = fn_args.get("mode").and_then(Value::as_str).unwrap_or("any");
    let raw_timeout = fn_args.get("timeout_seconds");
    let parsed_timeout = match raw_timeout {
        None => Some(60.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let bad_timeout = parsed_timeout.is_none();
    let requested = parsed_timeout.unwrap_or(60.0);
    let clamped = requested.clamp(1.0, max_wait_s.max(1.0));
    json!({
        "ids": ids_in,
        "mode": mode,
        "timeout": clamped,
        "requested_timeout": requested,
        "was_clamped": requested > max_wait_s,
        "bad_timeout": bad_timeout,
    })
}

/// Validate `get_agent_result` tool arguments (`integration/_tools.py:_handle_get_agent_result`).
pub fn parse_get_agent_result_args(fn_args: &Value) -> Value {
    if let Some(raw_run) = fn_args.get("swarm_run_id").filter(|v| !v.is_null()) {
        if raw_run
            .as_str()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            let err_json = swarm_tool_error(
                "invalid_swarm_run_id",
                true,
                "swarm_run_id must be a non-empty string",
                "Pass the swarm_run_id from the spawn_agents handle or a <swarm-update>, or omit it for the current swarm.",
                &Map::new(),
            );
            return json!({"ok": false, "error_json": err_json});
        }
    }
    let swarm_run_id = fn_args
        .get("swarm_run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();

    if let Some(arr) = fn_args.get("agent_ids").and_then(Value::as_array) {
        if !arr.is_empty() {
            let ids: Vec<String> = arr
                .iter()
                .filter_map(|v| {
                    let s = match v {
                        Value::Null => String::new(),
                        Value::String(s) => s.trim().to_owned(),
                        other => other.to_string().trim().to_owned(),
                    };
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                })
                .collect();
            if ids.is_empty() {
                let err_json = swarm_tool_error(
                    "invalid_agent_id",
                    true,
                    "agent_ids contained no usable ids",
                    "Provide at least one non-empty agent id.",
                    &Map::new(),
                );
                return json!({"ok": false, "error_json": err_json});
            }
            return json!({
                "ok": true,
                "batch": true,
                "ids": ids,
                "swarm_run_id": swarm_run_id,
            });
        }
    }

    let agent_id = match fn_args.get("agent_id") {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim().to_owned(),
    };
    if agent_id.is_empty() {
        let err_json = swarm_tool_error(
            "invalid_agent_id",
            true,
            "agent_id (or agent_ids) is required",
            "Provide the agent_id (or agent_ids) to fetch.",
            &Map::new(),
        );
        return json!({"ok": false, "error_json": err_json});
    }
    json!({
        "ok": true,
        "batch": false,
        "agent_id": agent_id,
        "swarm_run_id": swarm_run_id,
    })
}

/// Format an uncaught exception from `execute_swarm_tool` into typed JSON error.
pub fn classify_tool_exception(
    fn_name: &str,
    phase: &str,
    exc_type: &str,
    exc_msg: &str,
    fn_args: &Value,
    is_worker: bool,
    controls: &[String],
) -> String {
    let detail = format!("{exc_type}: {exc_msg}");
    let mut ctx = Map::new();
    ctx.insert("tool".to_owned(), Value::String(fn_name.to_owned()));
    ctx.insert(
        "exception_type".to_owned(),
        Value::String(exc_type.to_owned()),
    );
    ctx.insert("phase".to_owned(), Value::String(phase.to_owned()));

    if matches!(fn_name, "send_agent_message" | "get_agent_messages") && phase == "dispatch" {
        ctx.insert(
            "submission_state".to_owned(),
            Value::String("unknown".to_owned()),
        );
        let next_action = message_recovery_action(
            fn_name,
            fn_args,
            is_worker,
            "swarm_tool_failed",
            "unknown",
            controls,
        );
        return swarm_tool_error("swarm_tool_failed", false, &detail, &next_action, &ctx);
    }

    let sub_state = if phase == "preparation" {
        "rejected"
    } else {
        "unknown"
    };
    ctx.insert(
        "submission_state".to_owned(),
        Value::String(sub_state.to_owned()),
    );
    ctx.insert("summary".to_owned(), Value::String(detail.clone()));
    let next_action = if phase == "preparation" {
        "Fix the reported configuration problem; no tool was invoked."
    } else {
        "The call failed without a confirmed receipt. Inspect the current swarm status/results before any new spawn; do not blindly repeat the call or assume that already-running work was rolled back."
    };
    swarm_tool_error("swarm_tool_failed", false, &detail, next_action, &ctx)
}

/// Check if any spec in a native-delegated session requires an unacknowledged actor checkpoint
/// (`integration/_rehydrate.py:_rehydrate_one_locked`).
pub fn check_native_actor_checkpoints_needed(
    specs: &[Value],
    agents: &[Value],
    is_continue: bool,
) -> bool {
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for a in agents {
        if let Some(aid) = a.get("agent_id").and_then(Value::as_str) {
            by_id.insert(aid, a);
        }
    }
    for spec in specs {
        let sid = spec.get("id").and_then(Value::as_str).unwrap_or("");
        let retained_id = spec
            .get("retained_agent_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let agent = by_id.get(sid).copied();
        let status = agent
            .and_then(|a| a.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let non_terminal = !matches!(status, "completed" | "failed" | "cancelled");
        let parent_stop_resumable = is_continue
            && status == "cancelled"
            && agent
                .and_then(|a| a.get("result"))
                .and_then(|r| r.get("recovery_reason"))
                .and_then(Value::as_str)
                == Some("parent_stop")
            && retained_id.is_empty();
        if non_terminal || parent_stop_resumable {
            return true;
        }
    }
    false
}

/// Assemble updated `parent_cfg` for a Continue rehydration (`integration/_rehydrate.py`).
pub fn build_continue_parent_cfg(
    original: &Value,
    child_policy_cfg: &Value,
    child_conv_policy: &Value,
    workspace_policy: &Value,
    resume_task_id: &str,
    resume_attempt_id: &Value,
) -> Value {
    let mut parent_cfg = child_policy_cfg.as_object().cloned().unwrap_or_default();
    if let Some(conv) = child_conv_policy.as_object() {
        for (k, v) in conv {
            parent_cfg.insert(k.clone(), v.clone());
        }
    }
    if let Some(pol) = workspace_policy.as_object().filter(|m| !m.is_empty()) {
        if let Some(primary) = pol.get("primaryPath").and_then(Value::as_str) {
            let mut project_paths: Vec<String> = vec![primary.to_owned()];
            let mut seen_pp: HashSet<String> = HashSet::from([primary.to_owned()]);
            let mut ro_paths: Vec<String> = Vec::new();
            let mut seen_ro: HashSet<String> = HashSet::new();
            if let Some(roots) = pol.get("roots").and_then(Value::as_object) {
                for state in roots.values() {
                    if let Some(path) = state.get("path").and_then(Value::as_str) {
                        if seen_pp.insert(path.to_owned()) {
                            project_paths.push(path.to_owned());
                        }
                        if state.get("access").and_then(Value::as_str) == Some("ro")
                            && seen_ro.insert(path.to_owned())
                        {
                            ro_paths.push(path.to_owned());
                        }
                    }
                }
            }
            parent_cfg.insert("projectPaths".to_owned(), json!(project_paths));
            parent_cfg.insert("readOnlyPaths".to_owned(), json!(ro_paths));
        }
    }
    if let Some(orig) = original.as_object() {
        for (k, v) in orig {
            if k.starts_with("_swarm") {
                parent_cfg.insert(k.clone(), v.clone());
            }
        }
    }
    parent_cfg.remove("_swarmRecoveryFailedAttempt");
    parent_cfg.insert(
        "_swarmParentAttemptId".to_owned(),
        resume_attempt_id.clone(),
    );
    parent_cfg.insert(
        "_swarmParentTaskId".to_owned(),
        Value::String(resume_task_id.to_owned()),
    );
    Value::Object(parent_cfg)
}

fn path_is_relative_to(path: &str, base: &str) -> bool {
    let p = std::path::Path::new(path);
    let b = std::path::Path::new(base);
    p.starts_with(b)
}

fn best_root_authority<'a>(path: &str, roots: &'a [(&str, &Value)]) -> Option<&'a Value> {
    let mut best: Option<(usize, &Value)> = None;
    for &(real_root_path, root_val) in roots {
        if path_is_relative_to(path, real_root_path) {
            let len = real_root_path.len();
            if best.map(|(b_len, _)| len >= b_len).unwrap_or(true) {
                best = Some((len, root_val));
            }
        }
    }
    best.map(|(_, v)| v)
}

/// Intersect restored workspace root policy with Continue's declared root policy
/// (`integration/_rehydrate.py:_continue_execution_parent`).
///
/// Expects canonical/realpath strings already resolved by the OS boundary in Python.
pub fn intersect_continue_roots(
    restored_roots: &Map<String, Value>,
    restored_real_paths: &Map<String, Value>,
    routed_currents: &Map<String, Value>,
    current_roots: &Map<String, Value>,
    current_real_paths: &Map<String, Value>,
    mapped_originals: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut out = restored_roots.clone();

    let cur_root_list: Vec<(&str, &Value)> = current_roots
        .iter()
        .filter_map(|(name, val)| {
            let rp = current_real_paths.get(name)?.as_str()?;
            Some((rp, val))
        })
        .collect();

    for (name, state) in out.iter_mut() {
        let cur_path = routed_currents
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(authority) = best_root_authority(cur_path, &cur_root_list) else {
            return Err("Original swarm root is no longer declared by Continue".to_owned());
        };
        if authority.get("access").and_then(Value::as_str) == Some("ro") {
            if let Some(m) = state.as_object_mut() {
                m.insert("access".to_owned(), Value::String("ro".to_owned()));
            }
        }
    }

    let orig_root_list: Vec<(&str, &Value)> = restored_roots
        .iter()
        .filter_map(|(name, val)| {
            let rp = restored_real_paths.get(name)?.as_str()?;
            Some((rp, val))
        })
        .collect();

    let mut existing_real_paths: HashSet<String> = restored_real_paths
        .values()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();

    for (name, state) in current_roots {
        let original = mapped_originals
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("");
        if original.is_empty() {
            continue;
        }
        let Some(authority) = best_root_authority(original, &orig_root_list) else {
            continue;
        };
        if existing_real_paths.contains(original) {
            continue;
        }
        let mut label = format!("continue-{name}");
        while out.keys().any(|k| k.eq_ignore_ascii_case(&label)) {
            label.push_str("-subroot");
        }
        let mut new_state = state.as_object().cloned().unwrap_or_default();
        let st_acc = state.get("access").and_then(Value::as_str).unwrap_or("rw");
        let auth_acc = authority
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or("rw");
        let eff_acc = if st_acc == "ro" || auth_acc == "ro" {
            "ro"
        } else {
            "rw"
        };
        new_state.insert("path".to_owned(), Value::String(original.to_owned()));
        new_state.insert("access".to_owned(), Value::String(eff_acc.to_owned()));
        out.insert(label, Value::Object(new_state));
        existing_real_paths.insert(original.to_owned());
    }

    Ok(out)
}

/// Plan stale session eviction & excess terminal retirement (`integration/_state.py:_cleanup_stale_sessions`).
pub fn plan_stale_session_cleanup(
    entries: &[Value],
    now: f64,
    ttl_seconds: f64,
    max_sessions: usize,
) -> Value {
    let mut retire_suspended: Vec<String> = Vec::new();
    let mut expire_keys: Vec<String> = Vec::new();
    let mut removed: HashSet<String> = HashSet::new();

    for e in entries {
        let Some(obj) = e.as_object() else {
            continue;
        };
        let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let ts = obj.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0);
        let has_live_driver = obj
            .get("has_live_driver")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_live_work = obj
            .get("has_live_work")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let key_is_live = obj
            .get("key_is_live")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_producing = obj
            .get("is_producing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_restart_suspended = obj
            .get("is_restart_suspended")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if now - ts > ttl_seconds
            && !has_live_driver
            && !has_live_work
            && !key_is_live
            && !is_producing
        {
            if is_restart_suspended {
                retire_suspended.push(key.to_owned());
            } else {
                expire_keys.push(key.to_owned());
            }
            removed.insert(key.to_owned());
        }
    }

    let remaining_active = entries
        .iter()
        .filter(|e| {
            e.get("in_active_sessions")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                && !removed.contains(e.get("key").and_then(Value::as_str).unwrap_or(""))
        })
        .count();

    let mut evict_terminal_excess: Vec<String> = Vec::new();
    if remaining_active > max_sessions {
        let excess = remaining_active - max_sessions;
        let mut terminals: Vec<(f64, String)> = entries
            .iter()
            .filter_map(|e| {
                let obj = e.as_object()?;
                let key = obj.get("key")?.as_str()?;
                if removed.contains(key) {
                    return None;
                }
                if !obj
                    .get("in_active_sessions")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                {
                    return None;
                }
                if !obj
                    .get("is_terminated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return None;
                }
                let ts = obj.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0);
                Some((ts, key.to_owned()))
            })
            .collect();
        terminals.sort_by(|a, b| a.0.total_cmp(&b.0));
        evict_terminal_excess = terminals.into_iter().take(excess).map(|(_, k)| k).collect();
    }

    json!({
        "retire_suspended": retire_suspended,
        "expire_keys": expire_keys,
        "evict_terminal_excess": evict_terminal_excess,
    })
}

/// Validate a `swarm.agents.page` storage response (`persistence.py:load_session`).
pub fn validate_agent_page_response(
    page: &Value,
    exact_cut: bool,
    prev_snapshot_cut: Option<&str>,
    prev_after: Option<&str>,
) -> Result<Value, String> {
    let Some(obj) = page.as_object() else {
        return Err("Invalid swarm agent page".to_owned());
    };
    let Some(rows) = obj.get("agents").and_then(Value::as_array) else {
        return Err("Invalid swarm agent page".to_owned());
    };
    let cursor = obj.get("next_after_agent_id");
    let mut snapshot_cut: Option<String> = None;
    if exact_cut {
        let token = obj
            .get("snapshot_cut")
            .and_then(Value::as_str)
            .ok_or_else(|| "Invalid swarm snapshot cut response".to_owned())?;
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || prev_snapshot_cut.map(|p| p != token).unwrap_or(false)
        {
            return Err("Invalid swarm snapshot cut response".to_owned());
        }
        snapshot_cut = Some(token.to_owned());
    }
    let next_cursor = match cursor {
        None | Some(Value::Null) => None,
        Some(c) => {
            let last_id = rows.last().and_then(|r| r.get("agent_id"));
            if rows.is_empty()
                || last_id != Some(c)
                || (prev_after.is_some() && c.as_str() == prev_after)
            {
                return Err("Swarm agent page continuation did not advance".to_owned());
            }
            Some(c.clone())
        }
    };
    Ok(json!({
        "snapshot_cut": snapshot_cut,
        "next_cursor": next_cursor,
    }))
}

/// Build a canonical run-result archive record (`persistence.py:save_run_result`).
#[allow(clippy::too_many_arguments)]
pub fn build_run_result_record(
    owner: i64,
    tenant_id: &Value,
    conversation_id: &str,
    swarm_key: &str,
    swarm_run_id: &str,
    agent_id: &str,
    role: &str,
    objective: &str,
    status: &str,
    result: &Map<String, Value>,
    recorded_at_ms: i64,
    format: &str,
) -> Value {
    json!({
        "format": format,
        "ownerId": owner,
        "tenantId": tenant_id,
        "conversationId": conversation_id,
        "swarmKey": swarm_key,
        "swarmRunId": swarm_run_id,
        "agentId": agent_id,
        "role": role,
        "objective": objective,
        "status": if status.is_empty() { "unknown" } else { status },
        "result": Value::Object(swarm_archive_result(result, None)),
        "recordedAtMs": recorded_at_ms,
    })
}

/// Validate a loaded `record.get` run-result envelope (`persistence.py:load_run_result`).
pub fn validate_run_result_record(
    row: &Value,
    format: &str,
    owner: i64,
    swarm_run_id: &str,
    agent_id: &str,
) -> Result<Value, String> {
    let value = row.as_object().and_then(|m| m.get("value"));
    let Some(v) = value.and_then(Value::as_object) else {
        return Err("Invalid swarm run result record".to_owned());
    };
    if v.get("format").and_then(Value::as_str) != Some(format)
        || v.get("ownerId").and_then(Value::as_i64) != Some(owner)
        || v.get("swarmRunId").and_then(Value::as_str) != Some(swarm_run_id)
        || v.get("agentId").and_then(Value::as_str) != Some(agent_id)
        || !v.get("result").map(Value::is_object).unwrap_or(false)
    {
        return Err("Invalid swarm run result record".to_owned());
    }
    Ok(Value::Object(v.clone()))
}

/// Validate `swarm.resumable.list` rows (`persistence.py:list_resumable_session_keys`).
pub fn validate_resumable_rows(rows: &Value) -> Result<Vec<String>, String> {
    let Some(arr) = rows.as_array() else {
        return Err("Invalid swarm resumable index response".to_owned());
    };
    let mut keys = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(k) = row
            .as_object()
            .and_then(|m| m.get("swarm_key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("Invalid swarm resumable index response".to_owned());
        };
        keys.push(k.to_owned());
    }
    Ok(keys)
}

/// Project one durable session snapshot into archiveable run-result entries
/// (`persistence.py:_archive_snapshot`).
pub fn plan_archive_snapshot(swarm_key: &str, row: &Value) -> Value {
    let Some(row_obj) = row.as_object() else {
        return json!({"valid": false});
    };
    let config = row_obj.get("config").and_then(Value::as_object);
    let swarm_run_id = row_obj.get("task_id").and_then(Value::as_str).unwrap_or("");
    if swarm_run_id.is_empty() {
        return json!({"valid": false});
    }
    let parent_cfg = config
        .and_then(|c| c.get("parent_cfg"))
        .and_then(Value::as_object);
    let tenant_id = parent_cfg
        .and_then(|p| p.get("_tenant_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let conv_id = row_obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let epoch = row_obj
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut entries: Vec<Value> = Vec::new();
    let mut has_invalid_agent = false;
    if let Some(agents) = row_obj.get("agents").and_then(Value::as_array) {
        for agent in agents {
            let Some(a_obj) = agent.as_object() else {
                has_invalid_agent = true;
                continue;
            };
            let Some(aid) = a_obj
                .get("agent_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                has_invalid_agent = true;
                continue;
            };
            let raw_res = a_obj
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let rounds_used = a_obj.get("rounds_used").and_then(Value::as_i64);
            entries.push(json!({
                "tenant_id": tenant_id,
                "conversation_id": conv_id,
                "swarm_key": swarm_key,
                "swarm_run_id": swarm_run_id,
                "agent_id": aid,
                "role": a_obj.get("role").and_then(Value::as_str).unwrap_or(""),
                "objective": a_obj.get("objective").and_then(Value::as_str).unwrap_or(""),
                "status": a_obj.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown"),
                "result": Value::Object(swarm_archive_result(&raw_res, rounds_used)),
                "checkpoint_writer_epoch": epoch,
            }));
        }
    }
    json!({
        "valid": true,
        "has_invalid_agent": has_invalid_agent,
        "conv_id": row_obj.get("conv_id").cloned().unwrap_or(Value::Null),
        "task_id": row_obj.get("task_id").cloned().unwrap_or(Value::Null),
        "entries": entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_accounting_tracks_owners_without_caps() {
        let mut gate = ExecutionAccountingEngine::new();
        gate.acquire("u1".into());
        gate.acquire("u1".into());
        gate.acquire("u2".into());
        let snap = gate.snapshot();
        assert_eq!(snap["capacity"], 0);
        assert_eq!(snap["active"], 3);
        assert_eq!(snap["activeOwners"], 2);
        assert_eq!(snap["peakActive"], 3);
        gate.release("u1").unwrap();
        assert_eq!(gate.snapshot()["active"], 2);
        assert!(gate.release("non-owner").is_err());
    }

    #[test]
    fn plans_child_budget_slices_and_detects_exhaustion() {
        let res =
            plan_child_execution_limits(Some(1000), Some(10), Value::Null, 200, 100, 100, 0, 2, 3);
        assert_eq!(res["limits"]["max_tokens"], 200);
        assert_eq!(res["limits"]["max_tool_calls"], 2);
        assert!(res["exhausted"].is_null());

        let ex = plan_child_execution_limits(Some(100), None, Value::Null, 100, 0, 0, 0, 0, 2);
        assert!(ex["limits"].is_null());
        assert_eq!(ex["exhausted"][0], 0);
    }

    #[test]
    fn plans_stale_session_cleanup_without_evicting_live_work() {
        let entries = vec![
            json!({"key": "live", "timestamp": 10.0, "has_live_driver": true, "has_live_work": false, "key_is_live": false, "is_producing": false, "is_restart_suspended": false, "is_terminated": false, "in_active_sessions": true}),
            json!({"key": "stale", "timestamp": 10.0, "has_live_driver": false, "has_live_work": false, "key_is_live": false, "is_producing": false, "is_restart_suspended": false, "is_terminated": true, "in_active_sessions": true}),
            json!({"key": "susp", "timestamp": 10.0, "has_live_driver": false, "has_live_work": false, "key_is_live": false, "is_producing": false, "is_restart_suspended": true, "is_terminated": false, "in_active_sessions": true}),
        ];
        let plan = plan_stale_session_cleanup(&entries, 5000.0, 1800.0, 10);
        assert_eq!(plan["expire_keys"], json!(["stale"]));
        assert_eq!(plan["retire_suspended"], json!(["susp"]));
        assert_eq!(plan["evict_terminal_excess"], json!([]));
    }
}

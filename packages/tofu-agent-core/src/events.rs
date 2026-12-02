//! Pure-Rust streaming-event and push-frame contract registry & validator.
//!
//! Canonical source embedded at compile time: `contracts/events_v1.json`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::CoreError;

const EVENTS_CONTRACT_JSON: &str = include_str!("../../../contracts/events_v1.json");

const EVENT_UNDECLARED_HINT: &str =
    "add it to the EventSpec schema + fields prose in lib/agent_core/events.py";
const PUSH_UNDECLARED_HINT: &str =
    "add it to the PushFrameSpec schema + fields prose in lib/agent_core/events.py";

#[derive(Debug, Clone)]
pub struct CompiledField {
    pub name: String,
    pub kind: String,
    pub required: bool,
    pub allow_str: bool,
    pub allow_bool: bool,
    pub allow_int: bool,
    pub allow_number: bool,
    pub allow_dict: bool,
    pub allow_list: bool,
    pub allow_none: bool,
}

impl CompiledField {
    fn from_spec(name: String, kind: String, required: bool) -> Self {
        let mut f = Self {
            name,
            kind: kind.clone(),
            required,
            allow_str: false,
            allow_bool: false,
            allow_int: false,
            allow_number: false,
            allow_dict: false,
            allow_list: false,
            allow_none: false,
        };
        for part in kind.split('|') {
            match part.trim() {
                "str" => f.allow_str = true,
                "bool" => f.allow_bool = true,
                "int" => f.allow_int = true,
                "number" => f.allow_number = true,
                "dict" => f.allow_dict = true,
                "list" => f.allow_list = true,
                "None" => f.allow_none = true,
                _ => {}
            }
        }
        f
    }

    pub fn matches_tag(&self, kind_tag: &str) -> bool {
        match kind_tag {
            "str" => self.allow_str,
            "bool" => self.allow_bool,
            "int" => self.allow_int || self.allow_number,
            "float" => self.allow_number,
            "dict" => self.allow_dict,
            "list" => self.allow_list,
            "NoneType" => self.allow_none,
            _ => false,
        }
    }

    pub fn matches_json(&self, val: &Value) -> bool {
        match val {
            Value::Null => self.allow_none,
            Value::Bool(_) => self.allow_bool,
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    self.allow_int || self.allow_number
                } else {
                    self.allow_number
                }
            }
            Value::String(_) => self.allow_str,
            Value::Array(_) => self.allow_list,
            Value::Object(_) => self.allow_dict,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledSchema {
    pub fields: HashMap<String, CompiledField>,
    pub required: Vec<String>,
}

impl CompiledSchema {
    fn from_json(arr: &[Value]) -> Self {
        let mut fields = HashMap::with_capacity(arr.len());
        let mut required = Vec::new();
        for item in arr {
            if let Some(obj) = item.as_object() {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let kind = obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let req = obj
                    .get("required")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if req {
                    required.push(name.clone());
                }
                let cf = CompiledField::from_spec(name.clone(), kind, req);
                fields.insert(name, cf);
            }
        }
        Self { fields, required }
    }

    pub fn violations_from_tags(
        &self,
        entries: &[(String, String, String)],
        undeclared_hint: &str,
    ) -> Vec<String> {
        let mut violations = Vec::new();
        let mut present = HashSet::with_capacity(entries.len());
        for (name, kind_tag, type_name) in entries {
            present.insert(name.as_str());
            if name == "type" {
                continue;
            }
            match self.fields.get(name) {
                None => {
                    violations.push(format!(
                        "undeclared field {} ({undeclared_hint})",
                        py_repr_str(name)
                    ));
                }
                Some(spec) => {
                    if !spec.matches_tag(kind_tag) {
                        violations.push(format!(
                            "field {} expects {}, got {}",
                            py_repr_str(name),
                            spec.kind,
                            type_name
                        ));
                    }
                }
            }
        }
        for req in &self.required {
            if !present.contains(req.as_str()) {
                violations.push(format!("missing required field {}", py_repr_str(req)));
            }
        }
        violations
    }

    pub fn violations_from_value(
        &self,
        obj: &Map<String, Value>,
        undeclared_hint: &str,
    ) -> Vec<String> {
        let mut violations = Vec::new();
        for (name, val) in obj {
            if name == "type" {
                continue;
            }
            match self.fields.get(name) {
                None => {
                    violations.push(format!(
                        "undeclared field {} ({undeclared_hint})",
                        py_repr_str(name)
                    ));
                }
                Some(spec) => {
                    if !spec.matches_json(val) {
                        violations.push(format!(
                            "field {} expects {}, got {}",
                            py_repr_str(name),
                            spec.kind,
                            json_py_type_name(val)
                        ));
                    }
                }
            }
        }
        for req in &self.required {
            if !obj.contains_key(req) {
                violations.push(format!("missing required field {}", py_repr_str(req)));
            }
        }
        violations
    }
}

#[derive(Debug)]
pub struct EventRegistry {
    pub raw_document: Value,
    pub event_contract_version: i64,
    pub push_frame_contract_version: i64,
    pub event_schemas: HashMap<String, Option<CompiledSchema>>,
    pub event_terminal: HashSet<String>,
    pub event_interaction: HashSet<String>,
    pub phase_values: HashSet<String>,
    pub push_schemas: HashMap<String, Option<CompiledSchema>>,
    pub clock_stamped_types: HashSet<String>,
    pub transport_types: HashSet<String>,
    pub capabilities_dict: Value,
}

static REGISTRY: OnceLock<EventRegistry> = OnceLock::new();

pub fn registry() -> &'static EventRegistry {
    REGISTRY.get_or_init(load_registry)
}

fn load_registry() -> EventRegistry {
    let mut doc: Value = serde_json::from_str(EVENTS_CONTRACT_JSON)
        .expect("embedded contracts/events_v1.json must be valid JSON");
    if let Some(obj) = doc.as_object_mut() {
        obj.shift_remove("$comment");
    }
    let root = doc.as_object().expect("events_v1 root object");
    let event_contract_version = root
        .get("eventContractVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let push_frame_contract_version = root
        .get("pushFrameContractVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);

    let clock_stamped_types: HashSet<String> = root
        .get("clockStampedTypes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let transport_types: HashSet<String> = root
        .get("transportTypes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut event_schemas = HashMap::new();
    let mut event_terminal = HashSet::new();
    let mut event_interaction = HashSet::new();
    let mut by_category: Map<String, Value> = Map::new();

    if let Some(events) = root.get("events").and_then(Value::as_array) {
        for spec in events {
            let Some(so) = spec.as_object() else {
                continue;
            };
            let Some(ty) = so.get("type").and_then(Value::as_str) else {
                continue;
            };
            let cat = so.get("category").and_then(Value::as_str).unwrap_or("");
            let purpose = so.get("purpose").and_then(Value::as_str).unwrap_or("");
            let terminal = so.get("terminal").and_then(Value::as_bool).unwrap_or(false);
            let req_resp = so
                .get("requiresResponse")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let read_policy = so
                .get("readPolicy")
                .and_then(Value::as_str)
                .unwrap_or("durable");
            let since = so.get("since").and_then(Value::as_i64).unwrap_or(1);
            let fields = so
                .get("fields")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let schema_val = so.get("schema").cloned().unwrap_or(Value::Null);
            let compiled = schema_val
                .as_array()
                .map(|arr| CompiledSchema::from_json(arr));
            event_schemas.insert(ty.to_owned(), compiled);
            if terminal {
                event_terminal.insert(ty.to_owned());
            }
            if req_resp {
                event_interaction.insert(ty.to_owned());
            }
            let entry = json!({
                "type": ty,
                "purpose": purpose,
                "terminal": terminal,
                "requires_response": req_resp,
                "fields": fields,
                "schema": schema_val,
                "since": since,
                "read_policy": read_policy,
            });
            let list = by_category
                .entry(cat.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = list.as_array_mut() {
                arr.push(entry);
            }
        }
    }

    let mut phase_values = HashSet::new();
    let mut by_domain: Map<String, Value> = Map::new();
    if let Some(phases) = root.get("phases").and_then(Value::as_array) {
        for spec in phases {
            let Some(so) = spec.as_object() else {
                continue;
            };
            let Some(ph) = so.get("phase").and_then(Value::as_str) else {
                continue;
            };
            phase_values.insert(ph.to_owned());
            let purpose = so.get("purpose").and_then(Value::as_str).unwrap_or("");
            let since = so.get("since").and_then(Value::as_i64).unwrap_or(1);
            let fields = so
                .get("fields")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            if let Some(domains) = so.get("domains").and_then(Value::as_array) {
                for dom in domains.iter().filter_map(Value::as_str) {
                    let entry = json!({
                        "phase": ph,
                        "purpose": purpose,
                        "fields": fields,
                        "since": since,
                    });
                    let list = by_domain
                        .entry(dom.to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = list.as_array_mut() {
                        arr.push(entry);
                    }
                }
            }
        }
    }

    let mut push_schemas = HashMap::new();
    if let Some(frames) = root.get("pushFrames").and_then(Value::as_array) {
        for spec in frames {
            let Some(so) = spec.as_object() else {
                continue;
            };
            let Some(ty) = so.get("type").and_then(Value::as_str) else {
                continue;
            };
            let compiled = so
                .get("schema")
                .and_then(Value::as_array)
                .map(|arr| CompiledSchema::from_json(arr));
            push_schemas.insert(ty.to_owned(), compiled);
        }
    }

    let mut term_sorted: Vec<&String> = event_terminal.iter().collect();
    term_sorted.sort();
    let mut inter_sorted: Vec<&String> = event_interaction.iter().collect();
    inter_sorted.sort();

    let capabilities_dict = json!({
        "contract_version": event_contract_version,
        "transports": {
            "sse": ["/api/v1/tasks/<task_id>/stream"],
            "websocket": "/api/push",
            "cursor_replay": "/api/v1/tasks/<task_id>/events?cursor=N",
        },
        "terminal_types": term_sorted,
        "interaction_types": inter_sorted,
        "categories": by_category,
        "phases": by_domain,
    });

    EventRegistry {
        raw_document: doc,
        event_contract_version,
        push_frame_contract_version,
        event_schemas,
        event_terminal,
        event_interaction,
        phase_values,
        push_schemas,
        clock_stamped_types,
        transport_types,
        capabilities_dict,
    }
}

pub fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn json_py_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Validate a JSON event object directly (pure Rust `rlib` entrypoint).
pub fn validate_event_value(event: &Value) -> Vec<String> {
    let Some(obj) = event.as_object() else {
        return vec![format!("event is {}, not a dict", json_py_type_name(event))];
    };
    let Some(ty) = obj.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    let reg = registry();
    match reg.event_schemas.get(ty) {
        Some(Some(schema)) => schema.violations_from_value(obj, EVENT_UNDECLARED_HINT),
        _ => Vec::new(),
    }
}

/// Validate a JSON push frame directly (pure Rust `rlib` entrypoint).
pub fn validate_push_frame_value(frame: &Value) -> Vec<String> {
    let Some(obj) = frame.as_object() else {
        return vec![format!("frame is {}, not a dict", json_py_type_name(frame))];
    };
    let Some(ty) = obj.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    let reg = registry();
    match reg.push_schemas.get(ty) {
        Some(Some(schema)) => schema.violations_from_value(obj, PUSH_UNDECLARED_HINT),
        _ => Vec::new(),
    }
}

/// Validate an event from lightweight `(name, kind_tag, py_type_name)` field descriptors.
pub fn validate_event_tags(
    event_type: Option<&str>,
    fields: &[(String, String, String)],
) -> Vec<String> {
    let Some(ty) = event_type else {
        return Vec::new();
    };
    let reg = registry();
    match reg.event_schemas.get(ty) {
        Some(Some(schema)) => schema.violations_from_tags(fields, EVENT_UNDECLARED_HINT),
        _ => Vec::new(),
    }
}

/// Validate a push frame from lightweight `(name, kind_tag, py_type_name)` descriptors.
pub fn validate_push_frame_tags(
    frame_type: Option<&str>,
    fields: &[(String, String, String)],
) -> Vec<String> {
    let Some(ty) = frame_type else {
        return Vec::new();
    };
    let reg = registry();
    match reg.push_schemas.get(ty) {
        Some(Some(schema)) => schema.violations_from_tags(fields, PUSH_UNDECLARED_HINT),
        _ => Vec::new(),
    }
}

/// Validate an event/push frame against an ad-hoc custom schema (used when test
/// fixtures dynamically monkeypatch a synthetic contract into the registry).
pub fn validate_custom_schema_tags(
    schema_fields: &[Value],
    fields: &[(String, String, String)],
    is_push: bool,
) -> Vec<String> {
    let compiled = CompiledSchema::from_json(schema_fields);
    let hint = if is_push {
        PUSH_UNDECLARED_HINT
    } else {
        EVENT_UNDECLARED_HINT
    };
    compiled.violations_from_tags(fields, hint)
}

/// Check `build_event` invariants and return `(registered, stamp_emitted_at, unregistered_violations, schema_violations)`.
pub fn check_build_event(
    event_type: &str,
    fields: &[(String, String, String)],
    has_emitted_at: bool,
) -> (bool, bool, Vec<String>, Vec<String>) {
    let reg = registry();
    let registered = reg.event_schemas.contains_key(event_type);
    let unregistered_violations = if registered {
        Vec::new()
    } else {
        vec![format!(
            "unregistered event type {} — add an EventSpec to lib/agent_core/events.py (additive; no version bump needed)",
            py_repr_str(event_type)
        )]
    };
    let stamp_emitted_at = reg.clock_stamped_types.contains(event_type) && !has_emitted_at;
    let schema_violations = match reg.event_schemas.get(event_type) {
        Some(Some(schema)) => {
            if stamp_emitted_at {
                let mut augmented = Vec::with_capacity(fields.len() + 1);
                augmented.extend_from_slice(fields);
                augmented.push(("emittedAt".into(), "float".into(), "float".into()));
                schema.violations_from_tags(&augmented, EVENT_UNDECLARED_HINT)
            } else {
                schema.violations_from_tags(fields, EVENT_UNDECLARED_HINT)
            }
        }
        _ => Vec::new(),
    };
    (
        registered,
        stamp_emitted_at,
        unregistered_violations,
        schema_violations,
    )
}

/// Check `build_push_frame` invariants and return `(declared, violations)`.
pub fn check_build_push_frame(
    frame_type: &str,
    fields: &[(String, String, String)],
) -> (bool, Vec<String>) {
    let reg = registry();
    let declared = reg.push_schemas.contains_key(frame_type);
    let violations = match reg.push_schemas.get(frame_type) {
        Some(Some(schema)) => schema.violations_from_tags(fields, PUSH_UNDECLARED_HINT),
        _ => Vec::new(),
    };
    (declared, violations)
}

/// Required-on-read gate for durable reconstruction paths.
pub fn assert_registered_event_types(types: &[String], consumer: &str) -> Result<(), CoreError> {
    let reg = registry();
    let mut unknown = BTreeSet::new();
    for ty in types {
        if !reg.event_schemas.contains_key(ty) {
            unknown.insert(ty.as_str());
        }
    }
    if unknown.is_empty() {
        return Ok(());
    }
    let formatted: Vec<String> = unknown.into_iter().map(py_repr_str).collect();
    Err(CoreError::typed(
        "EventContractError",
        format!(
            "{consumer} read unregistered event type(s) [{}] from the durable task event log — written by a newer runtime or corrupted; refusing to reconstruct from a gutted log (register the type or restore from a snapshot)",
            formatted.join(", ")
        ),
    ))
}

/// Required-on-write gate of the task-stream delivery seam.
pub fn require_registered_event(
    event_type: Option<&str>,
    raw_type_repr: &str,
) -> Result<(), CoreError> {
    let reg = registry();
    if let Some(ty) = event_type {
        if reg.event_schemas.contains_key(ty) {
            return Ok(());
        }
    }
    Err(CoreError::typed(
        "EventContractError",
        format!(
            "unregistered event type {raw_type_repr} refused at task-event delivery - add an EventSpec to lib/agent_core/events.py and construct the frame with build_event"
        ),
    ))
}

pub fn is_registered(event_type: &str) -> bool {
    registry().event_schemas.contains_key(event_type)
}

pub fn is_registered_phase(phase: &str) -> bool {
    registry().phase_values.contains(phase)
}

/// Evaluate schema violation handling mode (`strict` / `warn` / `off`).
pub fn evaluate_violation(
    event_type_repr: &str,
    violations: &[String],
    env_mode: Option<&str>,
    is_pytest: bool,
    already_warned: bool,
) -> Result<Value, CoreError> {
    let mode = match env_mode.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("strict") => "strict",
        Some("warn") => "warn",
        Some("off") => "off",
        _ => {
            if is_pytest {
                "strict"
            } else {
                "warn"
            }
        }
    };
    if mode == "off" {
        return Ok(json!({ "action": "noop", "mode": "off" }));
    }
    let detail = violations.join("; ");
    if mode == "strict" {
        return Err(CoreError::typed(
            "EventContractError",
            format!("event {event_type_repr} violates its wire contract: {detail}"),
        ));
    }
    Ok(json!({
        "action": if already_warned { "noop" } else { "warn" },
        "mode": "warn",
        "detail": detail,
    }))
}

/// Extract event `type` strings from raw event/row envelopes and assert all are registered.
pub fn extract_types_and_assert(events: &Value, consumer: &str) -> Result<(), CoreError> {
    let mut types = Vec::new();
    if let Some(arr) = events.as_array() {
        for row in arr {
            let Some(ro) = row.as_object() else {
                continue;
            };
            let payload = ro.get("payload").and_then(Value::as_object).unwrap_or(ro);
            if let Some(ty) = payload.get("type").and_then(Value::as_str) {
                types.push(ty.to_owned());
            }
        }
    }
    assert_registered_event_types(&types, consumer)
}

/// Return canonical bootstrap sets (`event_types`, `phase_values`, `terminal_types`, `interaction_types`).
pub fn bootstrap_sets() -> Value {
    let reg = registry();
    let mut event_types: Vec<&str> = reg.event_schemas.keys().map(String::as_str).collect();
    event_types.sort_unstable();
    let mut phase_values: Vec<&str> = reg.phase_values.iter().map(String::as_str).collect();
    phase_values.sort_unstable();
    let mut terminal_types: Vec<&str> = reg.event_terminal.iter().map(String::as_str).collect();
    terminal_types.sort_unstable();
    let mut interaction_types: Vec<&str> =
        reg.event_interaction.iter().map(String::as_str).collect();
    interaction_types.sort_unstable();
    json!({
        "event_types": event_types,
        "phase_values": phase_values,
        "terminal_types": terminal_types,
        "interaction_types": interaction_types,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_embedded_events_contract() {
        let reg = registry();
        assert_eq!(reg.event_contract_version, 1);
        assert_eq!(reg.push_frame_contract_version, 1);
        assert!(reg.event_schemas.contains_key("tool_complete"));
        assert!(reg.event_schemas.contains_key("phase"));
        assert!(reg.event_terminal.contains("done"));
        assert!(reg.phase_values.contains("llm_thinking"));
        assert!(reg.push_schemas.contains_key("office.fact"));
    }

    #[test]
    fn validates_tool_complete_fields_strictly() {
        let ok = json!({
            "type": "tool_complete",
            "roundNum": 1,
            "toolCallId": "tc-1",
            "toolName": "read_files",
            "toolContent": "ok",
            "toolTokens": 120,
            "isError": false,
            "emittedAt": 1700000000000.0
        });
        assert!(validate_event_value(&ok).is_empty());

        let bad_bool = json!({
            "type": "tool_complete",
            "roundNum": 1,
            "toolCallId": "tc-1",
            "toolName": "read_files",
            "toolContent": "ok",
            "toolTokens": true,
        });
        let v = validate_event_value(&bad_bool);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("expects int") && v[0].contains("got bool"));
    }

    #[test]
    fn assert_registered_rejects_unknown_sorted() {
        let err = assert_registered_event_types(
            &["done".into(), "zebra_ev".into(), "alpha_ev".into()],
            "replay",
        )
        .unwrap_err();
        assert_eq!(err.error_type, "EventContractError");
        assert!(err.message.contains("['alpha_ev', 'zebra_ev']"));
    }
}

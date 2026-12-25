//! Pure-Rust, `#![forbid(unsafe_code)]` sandboxed async JavaScript runtime for
//! Programmatic Tool Calling (`execute` / `execute_program` / `execute_tools`).
//!
//! Security & Determinism Guarantees:
//! - Zero filesystem, network, process, timer, `import`/`require`, or `eval`.
//! - Hard ceilings: 32 KiB source, 50,000 VM steps, 64 call depth, 16 child
//!   tool calls, 16 catalog searches, 1 MiB encoded result.
//! - Native exact 64-bit+ `BigInt` (`i128`) backed by `tools_catalog::json_exact`
//!   so >53-bit numeric IDs never suffer IEEE-754 precision loss.
//! - `tools.observe(reason, data)` unwinds unconditionally through nested loops
//!   and `try / catch / finally` blocks for immediate model handoff.
//! - `Promise.all` and `tools.parallel` execute sibling read-only calls
//!   concurrently using scoped threads while preserving deterministic order.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::Mutex;

mod builtins;
mod paper_verification;
use builtins::{JsDate, JsSet};
use regex::{Captures, Regex, RegexBuilder};
use serde_json::{json, Map, Value};

use crate::tools_catalog::json_exact::{parse_exact_json, ExactJson};

pub const PTC_MAX_SOURCE_BYTES: usize = 32 * 1024;
pub const PTC_MAX_CHILD_CALLS: usize = 16;
pub const PTC_MAX_CATALOG_SEARCHES: usize = 16;
pub const PTC_MAX_STEPS: usize = 50_000;
pub const PTC_MAX_CALL_DEPTH: usize = 64;
pub const PTC_MAX_RESULT_BYTES: usize = 1024 * 1024;
const JS_MAX_SAFE_INT: i128 = 9_007_199_254_740_991;

/// Outcome of a single child tool invocation executed on behalf of a PTC script.
#[derive(Debug, Clone)]
pub struct PtcChildOutcome {
    pub call_id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    pub read_only: bool,
}

/// Keep original tool bytes separate from guest-authored JSON. Only the
/// former should pass through the exact tool decoder (including BigInt).
pub enum PtcLocalResult {
    Json(Value),
    Original(String),
}

/// Host bridge injected by `ProductionToolPort` so every nested tool call
/// passes through the exact same permission, disabled-tool, role, and approval
/// boundaries as top-level calls.
pub trait PtcHostBridge: Sync {
    fn preflight_child(&self, _name: &str) -> Result<(), String> {
        Ok(())
    }
    fn is_read_only(&self, tool_name: &str) -> bool;
    fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome;
    fn search_catalog(&self, args: &Value) -> Value;

    fn workflow(&self, _method: &str, _args: &[Value]) -> Result<PtcLocalResult, String> {
        Err("retained_result_unavailable".into())
    }

    /// Optional live lifecycle hook fired immediately before a child tool executes.
    fn on_child_start(&self, _tool_name: &str, _args: &Value, _call_index: usize) {}

    /// Optional live lifecycle hook fired immediately after a child tool settles.
    fn on_child_finish(&self, _outcome: &PtcChildOutcome, _call_index: usize) {}

    /// Optional live lifecycle hook fired after a `catalog.search(...)` completes.
    fn on_catalog_search(&self, _args: &Value, _result: &Value) {}
}

/// Structured execution telemetry for one PTC run, serialized to match
/// `frontend/src/conversation/presentation/program-execution-presentation.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtcExecutionStats {
    pub engine: &'static str,
    pub outcome: String,
    pub tool_calls: usize,
    pub successful_tool_calls: usize,
    pub call_stages: usize,
    pub parallel_stages: usize,
    pub catalog_searches: usize,
    pub result_reads: usize,
    pub steps: usize,
    pub result_bytes: usize,
    pub output_bytes: usize,
    pub truncated_results: usize,
}

impl Default for PtcExecutionStats {
    fn default() -> Self {
        Self::new("completed")
    }
}

impl PtcExecutionStats {
    pub fn new(outcome: impl Into<String>) -> Self {
        Self {
            engine: "tofu_ptc_rust",
            outcome: outcome.into(),
            tool_calls: 0,
            successful_tool_calls: 0,
            call_stages: 0,
            parallel_stages: 0,
            catalog_searches: 0,
            result_reads: 0,
            steps: 0,
            result_bytes: 0,
            output_bytes: 0,
            truncated_results: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "engine": self.engine,
            "outcome": self.outcome,
            "tool_calls": self.tool_calls,
            "successful_tool_calls": self.successful_tool_calls,
            "call_stages": self.call_stages,
            "parallel_stages": self.parallel_stages,
            "catalog_searches": self.catalog_searches,
            "result_reads": self.result_reads,
            "steps": self.steps,
            "result_bytes": self.result_bytes,
            "result_delivery": {
                "outputBytes": self.output_bytes,
                "truncatedResults": self.truncated_results,
            },
        })
    }
}

impl serde::Serialize for PtcExecutionStats {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

/// Result of executing one PTC JavaScript body.
#[derive(Debug, Clone)]
pub struct PtcExecutionResult {
    pub status: &'static str,
    pub value: Value,
    pub observe_reason: Option<String>,
    pub kept: Vec<Value>,
    pub child_calls: Vec<Value>,
    pub error: Option<String>,
    pub stats: PtcExecutionStats,
}

impl PtcExecutionResult {
    pub(super) fn model_payload(&self) -> Value {
        let is_error = self.status == "error";
        // Only the program's selection enters context. On failure expose progress
        // without copying successful arguments or unfiltered results into the prompt.
        let mut model_payload = Map::new();
        model_payload.insert("status".into(), Value::String(self.status.to_owned()));
        if let Some(reason) = &self.observe_reason {
            model_payload.insert("reason".into(), Value::String(reason.clone()));
            model_payload.insert("data".into(), self.value.clone());
        } else if let Some(err) = &self.error {
            model_payload.insert("error".into(), Value::String(err.clone()));
            if err.starts_with("SecurityError:") || err.starts_with("SyntaxError:") {
                model_payload.insert("hint".into(),json!("Sandboxed JS has no imports, processes, filesystem or network. Use tools.inputs() and tools.result({ref}) for past data, await catalog.search(query) and await tools.invoke(name,args) for authorized access."));
            } else if err.starts_with("retained_result_unavailable")
                || err.starts_with("program_value_unavailable")
            {
                model_payload.insert("hint".into(), json!("Inspect tools.inputs() for available snapshots. Missing data is unknown. A fresh authorized read may be needed. Verify prior effects before any write."));
            } else if err.starts_with("Child tool '")
                || err.contains("cannot call method 'catch'")
                || err.starts_with("tools.value on failed receipt")
            {
                model_payload.insert("hint".into(), json!("tools.invoke stops on failure, even inside try/catch. For independent optional lookups use const r = await tools.call(name,args); if (r.status === 'ok') return await tools.value(r); return r.output; Treat unavailable evidence as unknown. Check prior effects before continuing."));
            } else if err.contains("is not a function")
                || err.contains("tools.parallel")
                || err.contains("tools.callMany")
            {
                model_payload.insert(
                    "hint".into(),
                    Value::String(
                        "Use await tools.invoke(name, args) for a tool call. Batch independent reads with await Promise.all([tools.invoke(n1, a1), ...]) or await tools.parallel([{name, arguments}])."
                            .into(),
                    ),
                );
            }
        } else {
            model_payload.insert("result".into(), self.value.clone());
        }
        if !self.kept.is_empty() {
            model_payload.insert("kept".into(), Value::Array(self.kept.clone()));
        }
        model_payload.insert(
            "stats".into(),
            json!({
                "outcome": self.stats.outcome,
                "tool_calls": self.stats.tool_calls,
            }),
        );
        let gaps: Vec<_> = self
            .child_calls
            .iter()
            .enumerate()
            .filter_map(|(index, call)| {
                let signal = call.get("sourceSignal")?.as_str()?;
                Some(json!({"index":index,"signal":signal}))
            })
            .collect();
        if !gaps.is_empty() {
            model_payload.insert("incompleteSources".into(), Value::Array(gaps));
        }
        if is_error {
            let completed: Vec<Value> = self
                .child_calls
                .iter()
                .enumerate()
                .filter(|(_, c)| c["is_error"] == false)
                .map(|(i, c)| json!({"call_id":c["call_id"], "name":c["name"], "index":i}))
                .collect();
            if !completed.is_empty() {
                model_payload.insert("completedCalls".into(), Value::Array(completed));
                model_payload.insert("recovery".into(), json!("Completed calls were not rolled back. Use tools.result({ref}) for retained snapshots. Verify uncertain effects before further writes. Do not repeat completed actions."));
            }
            let failed_calls: Vec<Value> = self
                .child_calls
                .iter()
                .filter(|c| c.get("is_error").and_then(Value::as_bool) == Some(true))
                .cloned()
                .collect();
            if !failed_calls.is_empty() {
                model_payload.insert("failedCalls".into(), Value::Array(failed_calls));
            }
        }
        Value::Object(model_payload)
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("status".into(), Value::String(self.status.to_owned()));
        if let Some(reason) = &self.observe_reason {
            obj.insert("reason".into(), Value::String(reason.clone()));
            obj.insert("data".into(), self.value.clone());
        } else if let Some(err) = &self.error {
            obj.insert("error".into(), Value::String(err.clone()));
        } else {
            obj.insert("result".into(), self.value.clone());
        }
        if !self.kept.is_empty() {
            obj.insert("kept".into(), Value::Array(self.kept.clone()));
        }
        obj.insert("childCalls".into(), Value::Array(self.child_calls.clone()));
        obj.insert("stats".into(), self.stats.to_json());
        Value::Object(obj)
    }

    /// Project the execution outcome into the canonical `(program_status, program_result, program_stats)`
    /// tuple consumed by `frontend/src/conversation/presentation/program-execution-presentation.ts`.
    pub fn to_program_output_payload(&self) -> (String, Value, Value) {
        let mut stats = self.stats.clone();
        match self.status {
            "ok" => {
                stats.outcome = "completed".to_owned();
                if stats.result_bytes == 0 {
                    stats.result_bytes = serde_json::to_string(&self.value)
                        .map(|s| s.len())
                        .unwrap_or(0);
                }
                ("completed".to_owned(), self.value.clone(), stats.to_json())
            }
            "observe" => {
                let reason = self
                    .observe_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("model_judgment_required")
                    .to_owned();
                let payload = json!({
                    "kind": "observation",
                    "reason": reason,
                    "data": self.value.clone(),
                });
                stats.outcome = "needs_model".to_owned();
                if stats.result_bytes == 0 {
                    stats.result_bytes = serde_json::to_string(&payload)
                        .map(|s| s.len())
                        .unwrap_or(0);
                }
                ("completed".to_owned(), payload, stats.to_json())
            }
            _ => {
                let message = self
                    .error
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "PTC execution failed".to_owned());
                let payload = json!({
                    "code": "program_error",
                    "message": message,
                });
                stats.outcome = "error".to_owned();
                ("error".to_owned(), payload, stats.to_json())
            }
        }
    }
}

// ── Runtime Value Model ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum PromiseState {
    Fulfilled(JsValue),
    Rejected(JsValue),
}

#[derive(Debug, Clone, Copy)]
enum PromiseSettlerKind {
    Resolve,
    Reject,
}

#[derive(Debug, Clone)]
enum JsValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(i128),
    String(String),
    Array(Vec<JsValue>),
    Object(BTreeMap<String, JsValue>),
    Function(JsFunc),
    Date(std::rc::Rc<std::cell::Cell<JsDate>>),
    Set(JsSet),
    Promise(Box<PromiseState>),
    PromiseSettler {
        state: std::rc::Rc<std::cell::RefCell<Option<PromiseState>>>,
        kind: PromiseSettlerKind,
    },
    /// Host namespace object (`tools`, `catalog`, `Math`, `JSON`, `Object`, `Array`, `Promise`).
    HostObject(&'static str),
    /// Deferred child call created inside `Promise.all([...])` array literal so
    /// sibling read-only calls run in parallel.
    PendingCall {
        name: String,
        args: Value,
        mode: PendingMode,
    },
    /// Deferred catalog search.
    PendingSearch(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingMode {
    Invoke,
    Call,
}

#[derive(Debug, Clone)]
struct JsFunc {
    params: Vec<Parameter>,
    body: Vec<Stmt>,
    captured: HashMap<String, JsValue>,
}

impl JsValue {
    fn from_exact_json_owned(v: ExactJson) -> Self {
        match v {
            ExactJson::Null => Self::Null,
            ExactJson::Bool(b) => Self::Bool(b),
            ExactJson::Number(s) => {
                if !s.contains(['.', 'e', 'E']) {
                    if let Ok(n) = s.parse::<i128>() {
                        if (-JS_MAX_SAFE_INT..=JS_MAX_SAFE_INT).contains(&n) {
                            return Self::Number(n as f64);
                        }
                        return Self::BigInt(n);
                    }
                }
                Self::Number(s.parse::<f64>().unwrap_or(f64::NAN))
            }
            ExactJson::String(s) => Self::String(s),
            ExactJson::Array(items) => {
                Self::Array(items.into_iter().map(Self::from_exact_json_owned).collect())
            }
            ExactJson::Object(entries) => {
                let mut map = BTreeMap::new();
                for (k, val) in entries {
                    map.insert(k, Self::from_exact_json_owned(val));
                }
                Self::Object(map)
            }
        }
    }

    fn from_serde(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    let wide = i as i128;
                    if (-JS_MAX_SAFE_INT..=JS_MAX_SAFE_INT).contains(&wide) {
                        Self::Number(i as f64)
                    } else {
                        Self::BigInt(wide)
                    }
                } else if let Some(u) = n.as_u64() {
                    let wide = u as i128;
                    if wide <= JS_MAX_SAFE_INT {
                        Self::Number(u as f64)
                    } else {
                        Self::BigInt(wide)
                    }
                } else {
                    Self::Number(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => Self::String(s.clone()),
            Value::Array(arr) => Self::Array(arr.iter().map(Self::from_serde).collect()),
            Value::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, val) in map {
                    out.insert(k.clone(), Self::from_serde(val));
                }
                Self::Object(out)
            }
        }
    }

    fn to_serde(&self) -> Result<Value, String> {
        match self {
            Self::Undefined | Self::Null => Ok(Value::Null),
            Self::Bool(b) => Ok(Value::Bool(*b)),
            Self::Number(n) => {
                if !n.is_finite() {
                    Ok(Value::Null)
                } else if n.fract() == 0.0 && *n >= (i64::MIN as f64) && *n <= (i64::MAX as f64) {
                    Ok(json!(*n as i64))
                } else {
                    Ok(json!(*n))
                }
            }
            Self::BigInt(bi) => {
                if let Ok(i) = i64::try_from(*bi) {
                    Ok(Value::Number(i.into()))
                } else if let Ok(u) = u64::try_from(*bi) {
                    Ok(Value::Number(u.into()))
                } else {
                    Ok(Value::String(bi.to_string()))
                }
            }
            Self::String(s) => Ok(Value::String(s.clone())),
            Self::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.to_serde()?);
                }
                Ok(Value::Array(out))
            }
            Self::Object(map) => {
                let mut out = Map::new();
                for (k, v) in map {
                    if matches!(v, Self::Undefined | Self::Function(_)) {
                        continue;
                    }
                    out.insert(k.clone(), v.to_serde()?);
                }
                Ok(Value::Object(out))
            }
            Self::Date(_) => {
                Err("Convert Date with toISOString() or getTime() before returning JSON".into())
            }
            Self::Set(_) => Err("Convert Set to Array.from(set) before returning JSON".into()),
            Self::Function(_) | Self::PromiseSettler { .. } | Self::HostObject(_) => {
                Ok(Value::Null)
            }
            Self::Promise(state) => match state.as_ref() {
                PromiseState::Fulfilled(inner) => inner.to_serde(),
                PromiseState::Rejected(_) => {
                    Err("Promise was rejected before serialization".into())
                }
            },
            Self::PendingCall { .. } | Self::PendingSearch(_) => {
                Err("Promise was not awaited before serialization".into())
            }
        }
    }

    fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::BigInt(b) => *b != 0,
            Self::String(s) => !s.is_empty(),
            Self::Array(_)
            | Self::Object(_)
            | Self::Set(_)
            | Self::Date(_)
            | Self::Function(_)
            | Self::PromiseSettler { .. }
            | Self::Promise(_)
            | Self::HostObject(_)
            | Self::PendingCall { .. }
            | Self::PendingSearch(_) => true,
        }
    }

    fn to_js_string(&self) -> String {
        match self {
            Self::Undefined => "undefined".into(),
            Self::Null => "null".into(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.is_nan() {
                    "NaN".into()
                } else if n.is_infinite() {
                    if *n > 0.0 { "Infinity" } else { "-Infinity" }.into()
                } else if n.fract() == 0.0 && n.abs() < 1e20 {
                    format!("{}", *n as i128)
                } else {
                    n.to_string()
                }
            }
            Self::BigInt(b) => b.to_string(),
            Self::String(s) => s.clone(),
            Self::Array(items) => items
                .iter()
                .map(Self::to_js_string)
                .collect::<Vec<_>>()
                .join(","),
            Self::Date(date) => date.get().display(),
            Self::Set(_) => "[object Set]".into(),
            Self::Object(_) => "[object Object]".into(),
            Self::Function(_) | Self::PromiseSettler { .. } => "[Function]".into(),
            Self::HostObject(name) => format!("[object {name}]"),
            Self::Promise(_) | Self::PendingCall { .. } | Self::PendingSearch(_) => {
                "[object Promise]".into()
            }
        }
    }

    fn to_number(&self) -> f64 {
        match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.0,
            Self::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Number(n) => *n,
            Self::BigInt(b) => *b as f64,
            Self::Date(date) => date.get().millis(),
            Self::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
            _ => f64::NAN,
        }
    }

    fn type_of(&self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Null
            | Self::Array(_)
            | Self::Object(_)
            | Self::HostObject(_)
            | Self::Set(_)
            | Self::Date(_) => "object",
            Self::Bool(_) => "boolean",
            Self::Number(_) => "number",
            Self::BigInt(_) => "bigint",
            Self::String(_) => "string",
            Self::Function(_) | Self::PromiseSettler { .. } => "function",
            Self::Promise(_) | Self::PendingCall { .. } | Self::PendingSearch(_) => "object",
        }
    }

    fn strict_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::BigInt(a), Self::BigInt(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            _ => false,
        }
    }

    fn loose_eq(&self, other: &Self) -> bool {
        if self.strict_eq(other) {
            return true;
        }
        match (self, other) {
            (Self::Null, Self::Undefined) | (Self::Undefined, Self::Null) => true,
            (Self::BigInt(a), Self::Number(b)) | (Self::Number(b), Self::BigInt(a)) => {
                b.is_finite() && b.fract() == 0.0 && (*b as i128) == *a
            }
            (Self::Number(a), Self::String(b)) | (Self::String(b), Self::Number(a)) => {
                b.trim().parse::<f64>().is_ok_and(|n| n == *a)
            }
            (Self::BigInt(a), Self::String(b)) | (Self::String(b), Self::BigInt(a)) => {
                b.trim().parse::<i128>().is_ok_and(|n| n == *a)
            }
            (Self::Bool(b), other) | (other, Self::Bool(b)) => {
                Self::Number(if *b { 1.0 } else { 0.0 }).loose_eq(other)
            }
            _ => false,
        }
    }

    fn accumulate_bytes(&self, limit: usize, total: &mut usize) -> bool {
        if *total > limit {
            return false;
        }
        let slot_size = std::mem::size_of::<Self>();
        let key_size = std::mem::size_of::<String>();
        let mut stack = vec![self];
        while let Some(val) = stack.pop() {
            if !add_within(total, slot_size, limit) {
                return false;
            }
            match val {
                Self::String(s) => {
                    if !add_within(total, s.len(), limit) {
                        return false;
                    }
                }
                Self::Array(items) => {
                    if items
                        .len()
                        .checked_mul(slot_size)
                        .is_none_or(|n| n > limit - *total)
                    {
                        return false;
                    }
                    stack.extend(items.iter());
                }
                Self::Object(map) => {
                    if map
                        .len()
                        .checked_mul(slot_size)
                        .is_none_or(|n| n > limit - *total)
                    {
                        return false;
                    }
                    for (k, v) in map {
                        if !add_within(total, key_size, limit) || !add_within(total, k.len(), limit)
                        {
                            return false;
                        }
                        stack.push(v);
                    }
                }
                Self::Promise(state) => match state.as_ref() {
                    PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => stack.push(v),
                },
                Self::Set(set) => {
                    if !set.accumulate_bytes(limit, total) {
                        return false;
                    }
                }
                Self::Function(f) => {
                    if f.captured
                        .len()
                        .checked_mul(slot_size)
                        .is_none_or(|n| n > limit - *total)
                    {
                        return false;
                    }
                    for (k, v) in &f.captured {
                        if !add_within(total, key_size, limit) || !add_within(total, k.len(), limit)
                        {
                            return false;
                        }
                        stack.push(v);
                    }
                }
                _ => {}
            }
        }
        true
    }
}

fn add_within(total: &mut usize, add: usize, limit: usize) -> bool {
    match total.checked_add(add) {
        Some(next) if next <= limit => {
            *total = next;
            true
        }
        _ => false,
    }
}

fn object_map_bytes(
    map: &BTreeMap<String, JsValue>,
    skip_key: Option<&str>,
    limit: usize,
) -> Option<usize> {
    let key_size = std::mem::size_of::<String>();
    let mut total = 0usize;
    for (k, v) in map {
        if skip_key == Some(k.as_str()) {
            continue;
        }
        if !add_within(&mut total, key_size, limit)
            || !add_within(&mut total, k.len(), limit)
            || !v.accumulate_bytes(limit, &mut total)
        {
            return None;
        }
    }
    Some(total)
}

fn check_object_entry(
    map: &BTreeMap<String, JsValue>,
    key: &str,
    val: &JsValue,
    total: &mut usize,
    limit: usize,
) -> bool {
    let key_size = std::mem::size_of::<String>();
    let mut candidate = *total;
    if add_within(&mut candidate, key_size, limit)
        && add_within(&mut candidate, key.len(), limit)
        && val.accumulate_bytes(limit, &mut candidate)
    {
        *total = candidate;
        return true;
    }
    if !map.contains_key(key) {
        return false;
    }
    let Some(mut fresh) = object_map_bytes(map, Some(key), limit) else {
        return false;
    };
    if !add_within(&mut fresh, key_size, limit)
        || !add_within(&mut fresh, key.len(), limit)
        || !val.accumulate_bytes(limit, &mut fresh)
    {
        return false;
    }
    *total = fresh;
    true
}

// ── Lexer ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    BigInt(i128),
    Str(String),
    Template(Vec<TemplatePart>),
    Regex(String, String),
    // Punctuation
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Colon,
    Dot,
    DotDotDot,
    Question,
    QuestionDot,
    QuestionQuestion,
    Arrow,
    // Operators
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    PipeAssign,
    AmpAssign,
    CaretAssign,
    LtLtAssign,
    GtGtAssign,
    GtGtGtAssign,
    AndAndAssign,
    OrOrAssign,
    QuestionQuestionAssign,
    Plus,
    Minus,
    Star,
    StarStar,
    Slash,
    Percent,
    PlusPlus,
    MinusMinus,
    EqEq,
    EqEqEq,
    BangEq,
    BangEqEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    LtLt,
    GtGt,
    GtGtGt,
    Pipe,
    Amp,
    Caret,
    Tilde,
    AndAnd,
    OrOr,
    Bang,
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
enum TemplatePart {
    Literal { cooked: String, raw: String },
    Expr(String),
}

fn token_can_precede_regex(prev: Option<&Token>) -> bool {
    match prev {
        None => true,
        Some(
            Token::LParen
            | Token::LBrace
            | Token::LBracket
            | Token::Semi
            | Token::Comma
            | Token::Colon
            | Token::Question
            | Token::Arrow
            | Token::Assign
            | Token::PlusAssign
            | Token::MinusAssign
            | Token::StarAssign
            | Token::SlashAssign
            | Token::PercentAssign
            | Token::PipeAssign
            | Token::AmpAssign
            | Token::CaretAssign
            | Token::LtLtAssign
            | Token::GtGtAssign
            | Token::GtGtGtAssign
            | Token::AndAndAssign
            | Token::OrOrAssign
            | Token::QuestionQuestionAssign
            | Token::Plus
            | Token::Minus
            | Token::Star
            | Token::StarStar
            | Token::Slash
            | Token::Percent
            | Token::EqEq
            | Token::EqEqEq
            | Token::BangEq
            | Token::BangEqEq
            | Token::Lt
            | Token::LtEq
            | Token::Gt
            | Token::GtEq
            | Token::LtLt
            | Token::GtGt
            | Token::GtGtGt
            | Token::Pipe
            | Token::Amp
            | Token::Caret
            | Token::Tilde
            | Token::AndAnd
            | Token::OrOr
            | Token::QuestionQuestion
            | Token::Bang,
        ) => true,
        Some(Token::Ident(kw)) => matches!(
            kw.as_str(),
            "return" | "throw" | "case" | "typeof" | "void" | "in" | "of" | "await" | "else"
        ),
        _ => false,
    }
}

fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut tokens: Vec<Token> = Vec::with_capacity((n / 4).max(8));

    while i < n {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b >= 0x80 {
            let Some(ch) = src[i..].chars().next() else {
                break;
            };
            if ch.is_whitespace() {
                i += ch.len_utf8();
                continue;
            }
            return Err(format!("SyntaxError: unexpected character {ch:?}"));
        }
        // Comments
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        // Regex literal
        if b == b'/' && token_can_precede_regex(tokens.last()) {
            i += 1;
            let mut pat = String::new();
            let mut in_class = false;
            let mut closed = false;
            while let Some(c) = src[i..].chars().next() {
                let clen = c.len_utf8();
                if c == '\\' {
                    if let Some(next_c) = src[i + 1..].chars().next() {
                        pat.push(c);
                        pat.push(next_c);
                        i += 1 + next_c.len_utf8();
                        continue;
                    }
                }
                if c == '[' {
                    in_class = true;
                } else if c == ']' {
                    in_class = false;
                } else if c == '/' && !in_class {
                    i += 1;
                    closed = true;
                    break;
                } else if c == '\n' {
                    break;
                }
                pat.push(c);
                i += clen;
            }
            if !closed {
                return Err("SyntaxError: unterminated regex literal".into());
            }
            let flags_start = i;
            while i < n && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            tokens.push(Token::Regex(pat, src[flags_start..i].to_owned()));
            continue;
        }
        // Strings
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let content_start = i;
            let mut has_escape = false;
            let mut closed = false;
            // Fast path scan when string has no backslash escapes.
            while i < n {
                let c = bytes[i];
                if c == b'\\' {
                    has_escape = true;
                    break;
                }
                if c == quote {
                    let s = src[content_start..i].to_owned();
                    i += 1;
                    tokens.push(Token::Str(s));
                    closed = true;
                    break;
                }
                i += 1;
            }
            if closed {
                continue;
            }
            if !has_escape {
                return Err("SyntaxError: unterminated string literal".into());
            }
            let mut out = String::from(&src[content_start..i]);
            while let Some(c) = src[i..].chars().next() {
                if c == '\\' {
                    if let Some(esc) = src[i + 1..].chars().next() {
                        i += 1;
                        match esc {
                            'n' => {
                                out.push('\n');
                                i += 1;
                            }
                            'r' => {
                                out.push('\r');
                                i += 1;
                            }
                            't' => {
                                out.push('\t');
                                i += 1;
                            }
                            '\\' => {
                                out.push('\\');
                                i += 1;
                            }
                            '\'' => {
                                out.push('\'');
                                i += 1;
                            }
                            '"' => {
                                out.push('"');
                                i += 1;
                            }
                            '0' => {
                                out.push('\0');
                                i += 1;
                            }
                            'u' if i + 5 <= n
                                && bytes[i + 1..i + 5].iter().all(u8::is_ascii_hexdigit) =>
                            {
                                let hex_s = &src[i + 1..i + 5];
                                if let Ok(code) = u32::from_str_radix(hex_s, 16) {
                                    if let Some(uc) = char::from_u32(code) {
                                        out.push(uc);
                                        i += 5;
                                        continue;
                                    }
                                }
                                i += 1;
                            }
                            other => {
                                out.push(other);
                                i += other.len_utf8();
                            }
                        }
                        continue;
                    }
                }
                if c as u32 == quote as u32 {
                    i += 1;
                    closed = true;
                    break;
                }
                out.push(c);
                i += c.len_utf8();
            }
            if !closed {
                return Err("SyntaxError: unterminated string literal".into());
            }
            tokens.push(Token::Str(out));
            continue;
        }
        // Template literals (preserving both cooked and ES6 raw quasis for tagged templates / String.raw)
        if b == b'`' {
            i += 1;
            let mut parts = Vec::new();
            let mut cooked = String::new();
            let mut raw = String::new();
            let mut closed = false;
            while let Some(c) = src[i..].chars().next() {
                if c == '\r' {
                    cooked.push('\n');
                    raw.push('\n');
                    if i + 1 < n && bytes[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if c == '\\' {
                    if i + 1 < n && bytes[i + 1] == b'\r' {
                        raw.push('\\');
                        raw.push('\n');
                        if i + 2 < n && bytes[i + 2] == b'\n' {
                            i += 3;
                        } else {
                            i += 2;
                        }
                        continue;
                    }
                    if let Some(esc) = src[i + 1..].chars().next() {
                        i += 1;
                        raw.push('\\');
                        raw.push(esc);
                        match esc {
                            'n' => cooked.push('\n'),
                            'r' => cooked.push('\r'),
                            't' => cooked.push('\t'),
                            '`' => cooked.push('`'),
                            '$' => cooked.push('$'),
                            '\\' => cooked.push('\\'),
                            '\n' => {}
                            other => cooked.push(other),
                        }
                        i += esc.len_utf8();
                        continue;
                    }
                }
                if c == '$' && i + 1 < n && bytes[i + 1] == b'{' {
                    parts.push(TemplatePart::Literal {
                        cooked: std::mem::take(&mut cooked),
                        raw: std::mem::take(&mut raw),
                    });
                    i += 2;
                    let expr_start = i;
                    let Some(expr_end) = scan_template_expr_end(bytes, expr_start) else {
                        return Err("SyntaxError: unterminated template expression".into());
                    };
                    parts.push(TemplatePart::Expr(src[expr_start..expr_end].to_owned()));
                    i = expr_end + 1;
                    continue;
                }
                if c == '`' {
                    i += 1;
                    closed = true;
                    break;
                }
                cooked.push(c);
                raw.push(c);
                i += c.len_utf8();
            }
            if !closed {
                return Err("SyntaxError: unterminated template literal".into());
            }
            parts.push(TemplatePart::Literal { cooked, raw });
            tokens.push(Token::Template(parts));
            continue;
        }
        // Numbers / BigInt
        if b.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            let mut has_underscore = false;
            if b == b'0'
                && i + 1 < n
                && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
            {
                let (radix, label) = match bytes[i + 1] {
                    b'x' | b'X' => (16u32, "hex"),
                    b'b' | b'B' => (2u32, "binary"),
                    _ => (8u32, "octal"),
                };
                i += 2;
                while i < n && (bytes[i] == b'_' || (bytes[i] as char).is_digit(radix)) {
                    if bytes[i] == b'_' {
                        has_underscore = true;
                    }
                    i += 1;
                }
                let raw_slice = &src[start + 2..i];
                let owned;
                let raw = if has_underscore {
                    owned = raw_slice.replace('_', "");
                    owned.as_str()
                } else {
                    raw_slice
                };
                if i < n && bytes[i] == b'n' {
                    i += 1;
                    let v = i128::from_str_radix(raw, radix)
                        .map_err(|e| format!("SyntaxError: invalid {label} BigInt: {e}"))?;
                    tokens.push(Token::BigInt(v));
                } else {
                    let v = i128::from_str_radix(raw, radix)
                        .map_err(|e| format!("SyntaxError: invalid {label} number: {e}"))?;
                    tokens.push(Token::Number(v as f64));
                }
                continue;
            }
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                if bytes[i] == b'_' {
                    has_underscore = true;
                }
                i += 1;
            }
            if i < n && bytes[i] == b'.' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
                is_float = true;
                i += 1;
                while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    if bytes[i] == b'_' {
                        has_underscore = true;
                    }
                    i += 1;
                }
            }
            if i < n && matches!(bytes[i], b'e' | b'E') {
                is_float = true;
                i += 1;
                if i < n && matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    if bytes[i] == b'_' {
                        has_underscore = true;
                    }
                    i += 1;
                }
            }
            let raw_slice = &src[start..i];
            let owned;
            let raw = if has_underscore {
                owned = raw_slice.replace('_', "");
                owned.as_str()
            } else {
                raw_slice
            };
            if !is_float && i < n && bytes[i] == b'n' {
                i += 1;
                let v = raw
                    .parse::<i128>()
                    .map_err(|e| format!("SyntaxError: invalid BigInt: {e}"))?;
                tokens.push(Token::BigInt(v));
            } else {
                let v = raw
                    .parse::<f64>()
                    .map_err(|e| format!("SyntaxError: invalid number: {e}"))?;
                tokens.push(Token::Number(v));
            }
            continue;
        }
        // Identifiers & keywords
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            tokens.push(Token::Ident(src[start..i].to_owned()));
            continue;
        }
        // Multi-char operators
        if i + 3 < n
            && matches!(
                (b, bytes[i + 1], bytes[i + 2], bytes[i + 3]),
                (b'>', b'>', b'>', b'=')
            )
        {
            tokens.push(Token::GtGtGtAssign);
            i += 4;
            continue;
        }
        if i + 2 < n {
            match (b, bytes[i + 1], bytes[i + 2]) {
                (b'=', b'=', b'=') => {
                    tokens.push(Token::EqEqEq);
                    i += 3;
                    continue;
                }
                (b'!', b'=', b'=') => {
                    tokens.push(Token::BangEqEq);
                    i += 3;
                    continue;
                }
                (b'.', b'.', b'.') => {
                    tokens.push(Token::DotDotDot);
                    i += 3;
                    continue;
                }
                (b'>', b'>', b'>') => {
                    tokens.push(Token::GtGtGt);
                    i += 3;
                    continue;
                }
                (b'<', b'<', b'=') => {
                    tokens.push(Token::LtLtAssign);
                    i += 3;
                    continue;
                }
                (b'>', b'>', b'=') => {
                    tokens.push(Token::GtGtAssign);
                    i += 3;
                    continue;
                }
                (b'&', b'&', b'=') => {
                    tokens.push(Token::AndAndAssign);
                    i += 3;
                    continue;
                }
                (b'|', b'|', b'=') => {
                    tokens.push(Token::OrOrAssign);
                    i += 3;
                    continue;
                }
                (b'?', b'?', b'=') => {
                    tokens.push(Token::QuestionQuestionAssign);
                    i += 3;
                    continue;
                }
                _ => {}
            }
        }
        if i + 1 < n {
            let matched = match (b, bytes[i + 1]) {
                (b'=', b'>') => Some(Token::Arrow),
                (b'=', b'=') => Some(Token::EqEq),
                (b'!', b'=') => Some(Token::BangEq),
                (b'<', b'=') => Some(Token::LtEq),
                (b'>', b'=') => Some(Token::GtEq),
                (b'<', b'<') => Some(Token::LtLt),
                (b'>', b'>') => Some(Token::GtGt),
                (b'&', b'&') => Some(Token::AndAnd),
                (b'|', b'|') => Some(Token::OrOr),
                (b'?', b'?') => Some(Token::QuestionQuestion),
                (b'?', b'.') => Some(Token::QuestionDot),
                (b'+', b'+') => Some(Token::PlusPlus),
                (b'-', b'-') => Some(Token::MinusMinus),
                (b'+', b'=') => Some(Token::PlusAssign),
                (b'-', b'=') => Some(Token::MinusAssign),
                (b'*', b'=') => Some(Token::StarAssign),
                (b'/', b'=') => Some(Token::SlashAssign),
                (b'%', b'=') => Some(Token::PercentAssign),
                (b'|', b'=') => Some(Token::PipeAssign),
                (b'&', b'=') => Some(Token::AmpAssign),
                (b'^', b'=') => Some(Token::CaretAssign),
                (b'*', b'*') => Some(Token::StarStar),
                _ => None,
            };
            if let Some(tok) = matched {
                tokens.push(tok);
                i += 2;
                continue;
            }
        }
        let single = match b {
            b'(' => Token::LParen,
            b')' => Token::RParen,
            b'{' => Token::LBrace,
            b'}' => Token::RBrace,
            b'[' => Token::LBracket,
            b']' => Token::RBracket,
            b';' => Token::Semi,
            b',' => Token::Comma,
            b':' => Token::Colon,
            b'.' => Token::Dot,
            b'?' => Token::Question,
            b'=' => Token::Assign,
            b'+' => Token::Plus,
            b'-' => Token::Minus,
            b'*' => Token::Star,
            b'/' => Token::Slash,
            b'%' => Token::Percent,
            b'<' => Token::Lt,
            b'>' => Token::Gt,
            b'|' => Token::Pipe,
            b'&' => Token::Amp,
            b'^' => Token::Caret,
            b'~' => Token::Tilde,
            b'!' => Token::Bang,
            other => {
                return Err(format!(
                    "SyntaxError: unexpected character {:?}",
                    other as char
                ))
            }
        };
        tokens.push(single);
        i += 1;
    }
    tokens.push(Token::Eof);
    Ok(tokens)
}

/// Scan from the first byte after `${` inside a template literal to the matching `}`,
/// respecting nested `{...}`, single/double/backtick strings, escapes, and comments.
fn scan_template_expr_end(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    let mut i = start;
    let mut depth = 1usize;
    while i < n {
        match bytes[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            b'\'' | b'"' => {
                let quote = bytes[i];
                i += 1;
                while i < n {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'`' => {
                i += 1;
                while i < n {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'{' {
                        let close = scan_template_expr_end(bytes, i + 2)?;
                        i = close + 1;
                        continue;
                    }
                    if bytes[i] == b'`' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'/' if i + 1 < n && bytes[i + 1] == b'/' => {
                i += 2;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < n && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            _ => i += 1,
        }
    }
    None
}

// ── AST ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum ArrayPatternElem {
    Hole,
    Elem {
        pattern: Pattern,
        default: Option<Expr>,
    },
    Rest(Box<Pattern>),
}

#[derive(Debug, Clone)]
enum ObjectPatternKey {
    Static(String),
    Computed(Expr),
}

#[derive(Debug, Clone)]
enum ObjectPatternElem {
    Prop {
        key: ObjectPatternKey,
        pattern: Pattern,
        default: Option<Expr>,
    },
    Rest(String),
}

#[derive(Debug, Clone)]
enum Pattern {
    Ident(String),
    Array(Vec<ArrayPatternElem>),
    Object(Vec<ObjectPatternElem>),
}

#[derive(Debug, Clone)]
struct Parameter {
    pattern: Pattern,
    default: Option<Expr>,
    rest: bool,
}

#[derive(Debug, Clone)]
enum Stmt {
    VarDecl(Vec<(Pattern, Option<Expr>)>),
    FuncDecl {
        name: String,
        params: Vec<Parameter>,
        body: Vec<Stmt>,
    },
    Block(Vec<Stmt>),
    If {
        cond: Expr,
        then_br: Box<Stmt>,
        else_br: Option<Box<Stmt>>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    ForClassic {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Box<Stmt>,
    },
    ForOf {
        pattern: Pattern,
        iter: Expr,
        body: Box<Stmt>,
        is_in: bool,
    },
    Return(Option<Expr>),
    Throw(Expr),
    TryCatch {
        try_body: Vec<Stmt>,
        catch_param: Option<String>,
        catch_body: Option<Vec<Stmt>>,
        finally_body: Option<Vec<Stmt>>,
    },
    Break,
    Continue,
    Expr(Expr),
}

#[derive(Debug, Clone)]
enum ParsedTemplatePart {
    Literal { cooked: String, raw: String },
    Expr(Expr),
}

#[derive(Debug, Clone)]
enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(i128),
    Str(String),
    Template(Vec<ParsedTemplatePart>),
    TaggedTemplate {
        tag: Box<Expr>,
        cooked: Vec<String>,
        raw: Vec<String>,
        exprs: Vec<Expr>,
    },
    Regex(String, String),
    Ident(String),
    Array(Vec<ArrayItem>),
    Object(Vec<ObjectItem>),
    Arrow {
        params: Vec<Parameter>,
        body: Vec<Stmt>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_e: Box<Expr>,
        else_e: Box<Expr>,
    },
    Assign {
        target: Box<Expr>,
        op: AssignOp,
        value: Box<Expr>,
    },
    Member {
        object: Box<Expr>,
        prop: String,
        optional: bool,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
        optional: bool,
    },
    Call {
        construct: bool,
        optional: bool,
        callee: Box<Expr>,
        args: Vec<ArrayItem>,
    },
    Await(Box<Expr>),
    PrefixUpdate {
        target: Box<Expr>,
        inc: bool,
    },
    PostfixUpdate {
        target: Box<Expr>,
        inc: bool,
    },
    Sequence(Vec<Expr>),
}

#[derive(Debug, Clone)]
enum ArrayItem {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
enum ObjectItem {
    Prop(String, Expr),
    ComputedProp(Expr, Expr),
    Spread(Expr),
}

#[derive(Debug, Clone, Copy)]
enum UnaryOp {
    Neg,
    Pos,
    Not,
    BitNot,
    Typeof,
    Void,
}

#[derive(Debug, Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    BitOr,
    BitXor,
    BitAnd,
    Shl,
    Shr,
    Ushr,
    Eq,
    StrictEq,
    Neq,
    StrictNeq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    Nullish,
    In,
}

#[derive(Debug, Clone, Copy)]
enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitOr,
    BitAnd,
    BitXor,
    Shl,
    Shr,
    Ushr,
    And,
    Or,
    Nullish,
}

// ── Parser ───────────────────────────────────────────────────────────────────

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self::with_depth(tokens, 0)
    }

    fn with_depth(tokens: Vec<Token>, depth: usize) -> Self {
        Self {
            tokens,
            pos: 0,
            depth,
        }
    }

    fn guard_depth<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.depth >= PTC_MAX_CALL_DEPTH {
            return Err(format!(
                "SyntaxError: maximum nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
            ));
        }
        self.depth += 1;
        let res = f(self);
        self.depth -= 1;
        res
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s == kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<(), String> {
        if self.peek() == expected {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!(
                "SyntaxError: expected {expected:?}, got {:?}",
                self.peek()
            ))
        }
    }

    fn eat_semi(&mut self) {
        while matches!(self.peek(), Token::Semi) {
            self.pos += 1;
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>, String> {
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Token::Eof) {
            self.eat_semi();
            if matches!(self.peek(), Token::Eof) {
                break;
            }
            stmts.push(self.parse_stmt()?);
            self.eat_semi();
        }
        Ok(stmts)
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&Token::LBrace)?;
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Token::RBrace | Token::Eof) {
            self.eat_semi();
            if matches!(self.peek(), Token::RBrace | Token::Eof) {
                break;
            }
            stmts.push(self.parse_stmt()?);
            self.eat_semi();
        }
        self.expect(&Token::RBrace)?;
        Ok(stmts)
    }

    fn parse_pattern(&mut self) -> Result<Pattern, String> {
        self.guard_depth(Self::parse_pattern_inner)
    }

    fn parse_pattern_inner(&mut self) -> Result<Pattern, String> {
        match self.peek() {
            Token::Ident(name) => {
                let n = name.clone();
                self.pos += 1;
                Ok(Pattern::Ident(n))
            }
            Token::LBracket => {
                self.pos += 1;
                let mut elems = Vec::new();
                while !matches!(self.peek(), Token::RBracket | Token::Eof) {
                    if matches!(self.peek(), Token::Comma) {
                        elems.push(ArrayPatternElem::Hole);
                        self.pos += 1;
                        continue;
                    }
                    if matches!(self.peek(), Token::DotDotDot) {
                        self.pos += 1;
                        let rest_pat = self.parse_pattern()?;
                        elems.push(ArrayPatternElem::Rest(Box::new(rest_pat)));
                        break;
                    }
                    let pattern = self.parse_pattern()?;
                    let default = if matches!(self.peek(), Token::Assign) {
                        self.pos += 1;
                        Some(self.parse_assign()?)
                    } else {
                        None
                    };
                    elems.push(ArrayPatternElem::Elem { pattern, default });
                    if matches!(self.peek(), Token::Comma) {
                        self.pos += 1;
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(Pattern::Array(elems))
            }
            Token::LBrace => {
                self.pos += 1;
                let mut elems = Vec::new();
                while !matches!(self.peek(), Token::RBrace | Token::Eof) {
                    if matches!(self.peek(), Token::DotDotDot) {
                        self.pos += 1;
                        let Token::Ident(rest_name) = self.next() else {
                            return Err(
                                "SyntaxError: expected identifier after '...' in object destructuring"
                                    .into(),
                            );
                        };
                        elems.push(ObjectPatternElem::Rest(rest_name));
                        break;
                    }
                    let (key, shorthand_name) = if matches!(self.peek(), Token::LBracket) {
                        self.pos += 1;
                        let key_expr = self.parse_assign()?;
                        self.expect(&Token::RBracket)?;
                        (ObjectPatternKey::Computed(key_expr), None)
                    } else {
                        let k = match self.next() {
                            Token::Ident(k) | Token::Str(k) => k,
                            Token::Number(n) => n.to_string(),
                            other => {
                                return Err(format!(
                                    "SyntaxError: expected property name in destructuring, got {other:?}"
                                ))
                            }
                        };
                        (ObjectPatternKey::Static(k.clone()), Some(k))
                    };
                    let pattern = if matches!(self.peek(), Token::Colon) {
                        self.pos += 1;
                        self.parse_pattern()?
                    } else if let Some(name) = shorthand_name {
                        Pattern::Ident(name)
                    } else {
                        return Err(
                            "SyntaxError: computed destructuring property requires ':' binding"
                                .into(),
                        );
                    };
                    let default = if matches!(self.peek(), Token::Assign) {
                        self.pos += 1;
                        Some(self.parse_assign()?)
                    } else {
                        None
                    };
                    elems.push(ObjectPatternElem::Prop {
                        key,
                        pattern,
                        default,
                    });
                    if matches!(self.peek(), Token::Comma) {
                        self.pos += 1;
                    }
                }
                self.expect(&Token::RBrace)?;
                Ok(Pattern::Object(elems))
            }
            other => Err(format!("SyntaxError: invalid binding pattern {other:?}")),
        }
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        self.guard_depth(Self::parse_stmt_inner)
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, String> {
        if self.is_kw("import") || self.is_kw("export") {
            return Err(
                "SecurityError: import/export statements are disallowed in PTC sandbox".into(),
            );
        }
        if self.is_kw("const") || self.is_kw("let") || self.is_kw("var") {
            self.pos += 1;
            let mut declarations = Vec::new();
            loop {
                let pattern = self.parse_pattern()?;
                let init = if matches!(self.peek(), Token::Assign) {
                    self.pos += 1;
                    Some(self.parse_assign()?)
                } else {
                    None
                };
                declarations.push((pattern, init));
                if !matches!(self.peek(), Token::Comma) {
                    break;
                }
                self.pos += 1;
            }
            return Ok(Stmt::VarDecl(declarations));
        }
        if self.is_kw("async") && matches!(self.peek_at(1), Token::Ident(s) if s == "function") {
            self.pos += 1;
        }
        if self.eat_kw("function") {
            let Token::Ident(name) = self.next() else {
                return Err("SyntaxError: expected function name".into());
            };
            let params = self.parse_param_list()?;
            let body = self.parse_block()?;
            return Ok(Stmt::FuncDecl { name, params, body });
        }
        if matches!(self.peek(), Token::LBrace) {
            return Ok(Stmt::Block(self.parse_block()?));
        }
        if self.eat_kw("if") {
            self.expect(&Token::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            let then_br = Box::new(self.parse_stmt()?);
            let else_br = if self.eat_kw("else") {
                Some(Box::new(self.parse_stmt()?))
            } else {
                None
            };
            return Ok(Stmt::If {
                cond,
                then_br,
                else_br,
            });
        }
        if self.eat_kw("while") {
            self.expect(&Token::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::While { cond, body });
        }
        if self.eat_kw("for") {
            self.expect(&Token::LParen)?;
            let save = self.pos;
            let has_decl = self.eat_kw("const") || self.eat_kw("let") || self.eat_kw("var");
            if has_decl {
                if let Ok(pat) = self.parse_pattern() {
                    if self.eat_kw("of") {
                        let iter = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        let body = Box::new(self.parse_stmt()?);
                        return Ok(Stmt::ForOf {
                            pattern: pat,
                            iter,
                            body,
                            is_in: false,
                        });
                    }
                    if self.eat_kw("in") {
                        let iter = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        let body = Box::new(self.parse_stmt()?);
                        return Ok(Stmt::ForOf {
                            pattern: pat,
                            iter,
                            body,
                            is_in: true,
                        });
                    }
                }
            }
            self.pos = save;
            let init = if matches!(self.peek(), Token::Semi) {
                None
            } else {
                Some(Box::new(self.parse_stmt()?))
            };
            self.expect(&Token::Semi)?;
            let cond = if matches!(self.peek(), Token::Semi) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(&Token::Semi)?;
            let update = if matches!(self.peek(), Token::RParen) {
                None
            } else {
                Some(self.parse_sequence_expr()?)
            };
            self.expect(&Token::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::ForClassic {
                init,
                cond,
                update,
                body,
            });
        }
        if self.eat_kw("return") {
            if matches!(self.peek(), Token::Semi | Token::RBrace | Token::Eof) {
                return Ok(Stmt::Return(None));
            }
            return Ok(Stmt::Return(Some(self.parse_sequence_expr()?)));
        }
        if self.eat_kw("throw") {
            return Ok(Stmt::Throw(self.parse_sequence_expr()?));
        }
        if self.eat_kw("break") {
            return Ok(Stmt::Break);
        }
        if self.eat_kw("continue") {
            return Ok(Stmt::Continue);
        }
        if self.eat_kw("try") {
            let try_body = self.parse_block()?;
            let mut catch_param = None;
            let mut catch_body = None;
            if self.eat_kw("catch") {
                if matches!(self.peek(), Token::LParen) {
                    self.pos += 1;
                    if let Token::Ident(p) = self.next() {
                        catch_param = Some(p);
                    }
                    self.expect(&Token::RParen)?;
                }
                catch_body = Some(self.parse_block()?);
            }
            let finally_body = if self.eat_kw("finally") {
                Some(self.parse_block()?)
            } else {
                None
            };
            return Ok(Stmt::TryCatch {
                try_body,
                catch_param,
                catch_body,
                finally_body,
            });
        }
        Ok(Stmt::Expr(self.parse_sequence_expr()?))
    }

    fn parse_param_list(&mut self) -> Result<Vec<Parameter>, String> {
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            let rest = if matches!(self.peek(), Token::DotDotDot) {
                self.pos += 1;
                true
            } else {
                false
            };
            let pattern = self.parse_pattern()?;
            let default = if !rest && matches!(self.peek(), Token::Assign) {
                self.pos += 1;
                Some(self.parse_assign()?)
            } else {
                None
            };
            params.push(Parameter {
                pattern,
                default,
                rest,
            });
            if !matches!(self.peek(), Token::Comma) {
                break;
            }
            self.pos += 1;
        }
        self.expect(&Token::RParen)?;
        Ok(params)
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_assign()
    }

    fn parse_sequence_expr(&mut self) -> Result<Expr, String> {
        let first = self.parse_assign()?;
        if !matches!(self.peek(), Token::Comma) {
            return Ok(first);
        }
        let mut exprs = vec![first];
        while matches!(self.peek(), Token::Comma) {
            self.pos += 1;
            exprs.push(self.parse_assign()?);
        }
        Ok(Expr::Sequence(exprs))
    }

    fn try_parse_arrow(&mut self) -> Result<Option<Expr>, String> {
        let save = self.pos;
        let _is_async = self.eat_kw("async");
        // Single-param arrow: `x => ...`
        if let Token::Ident(p) = self.peek().clone() {
            if matches!(self.peek_at(1), Token::Arrow) {
                self.pos += 2;
                let body = if matches!(self.peek(), Token::LBrace) {
                    self.parse_block()?
                } else {
                    vec![Stmt::Return(Some(self.parse_assign()?))]
                };
                return Ok(Some(Expr::Arrow {
                    params: vec![Parameter {
                        pattern: Pattern::Ident(p),
                        default: None,
                        rest: false,
                    }],
                    body,
                }));
            }
        }
        // Multi-param arrow: `(a, b) => ...`
        if matches!(self.peek(), Token::LParen) && self.arrow_after_params() {
            if let Ok(params) = self.parse_param_list() {
                if matches!(self.peek(), Token::Arrow) {
                    self.pos += 1;
                    let body = if matches!(self.peek(), Token::LBrace) {
                        self.parse_block()?
                    } else {
                        vec![Stmt::Return(Some(self.parse_assign()?))]
                    };
                    return Ok(Some(Expr::Arrow { params, body }));
                }
            }
        }
        self.pos = save;
        Ok(None)
    }

    // Do not recursively parse default expressions while speculating about
    // ordinary parenthesized assignments. They would be reparsed at every level.
    fn arrow_after_params(&self) -> bool {
        let mut depth = 0;
        for (offset, token) in self.tokens[self.pos..].iter().enumerate() {
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 1 => {
                    return matches!(self.peek_at(offset + 1), Token::Arrow)
                }
                Token::RParen => depth -= 1,
                _ => {}
            }
        }
        false
    }

    fn parse_assign(&mut self) -> Result<Expr, String> {
        self.guard_depth(Self::parse_assign_inner)
    }

    fn parse_assign_inner(&mut self) -> Result<Expr, String> {
        if let Some(arrow) = self.try_parse_arrow()? {
            return Ok(arrow);
        }
        let left = self.parse_ternary()?;
        let op = match self.peek() {
            Token::Assign => Some(AssignOp::Set),
            Token::PlusAssign => Some(AssignOp::Add),
            Token::MinusAssign => Some(AssignOp::Sub),
            Token::StarAssign => Some(AssignOp::Mul),
            Token::SlashAssign => Some(AssignOp::Div),
            Token::PercentAssign => Some(AssignOp::Rem),
            Token::PipeAssign => Some(AssignOp::BitOr),
            Token::AmpAssign => Some(AssignOp::BitAnd),
            Token::CaretAssign => Some(AssignOp::BitXor),
            Token::LtLtAssign => Some(AssignOp::Shl),
            Token::GtGtAssign => Some(AssignOp::Shr),
            Token::GtGtGtAssign => Some(AssignOp::Ushr),
            Token::AndAndAssign => Some(AssignOp::And),
            Token::OrOrAssign => Some(AssignOp::Or),
            Token::QuestionQuestionAssign => Some(AssignOp::Nullish),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let value = self.parse_assign()?;
            return Ok(Expr::Assign {
                target: Box::new(left),
                op,
                value: Box::new(value),
            });
        }
        Ok(left)
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_binary(1)?;
        if matches!(self.peek(), Token::Question) {
            self.pos += 1;
            let then_e = self.parse_assign()?;
            self.expect(&Token::Colon)?;
            let else_e = self.parse_assign()?;
            return Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_e: Box::new(then_e),
                else_e: Box::new(else_e),
            });
        }
        Ok(cond)
    }

    fn binary_op_prec(tok: &Token) -> Option<(BinOp, u8, bool)> {
        match tok {
            Token::QuestionQuestion => Some((BinOp::Nullish, 1, false)),
            Token::OrOr => Some((BinOp::Or, 2, false)),
            Token::AndAnd => Some((BinOp::And, 3, false)),
            Token::Pipe => Some((BinOp::BitOr, 4, false)),
            Token::Caret => Some((BinOp::BitXor, 5, false)),
            Token::Amp => Some((BinOp::BitAnd, 6, false)),
            Token::EqEq => Some((BinOp::Eq, 7, false)),
            Token::EqEqEq => Some((BinOp::StrictEq, 7, false)),
            Token::BangEq => Some((BinOp::Neq, 7, false)),
            Token::BangEqEq => Some((BinOp::StrictNeq, 7, false)),
            Token::Lt => Some((BinOp::Lt, 8, false)),
            Token::LtEq => Some((BinOp::LtEq, 8, false)),
            Token::Gt => Some((BinOp::Gt, 8, false)),
            Token::GtEq => Some((BinOp::GtEq, 8, false)),
            Token::Ident(s) if s == "in" => Some((BinOp::In, 8, false)),
            Token::LtLt => Some((BinOp::Shl, 9, false)),
            Token::GtGt => Some((BinOp::Shr, 9, false)),
            Token::GtGtGt => Some((BinOp::Ushr, 9, false)),
            Token::Plus => Some((BinOp::Add, 10, false)),
            Token::Minus => Some((BinOp::Sub, 10, false)),
            Token::Star => Some((BinOp::Mul, 11, false)),
            Token::Slash => Some((BinOp::Div, 11, false)),
            Token::Percent => Some((BinOp::Rem, 11, false)),
            Token::StarStar => Some((BinOp::Pow, 12, true)),
            _ => None,
        }
    }

    // Precedence climbing keeps per-expression recursion shallow so deeply
    // nested expressions hit `PTC_MAX_CALL_DEPTH` cleanly without overflowing
    // the Rust thread stack.
    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        while let Some((op, prec, right_assoc)) = Self::binary_op_prec(self.peek()) {
            if prec < min_prec {
                break;
            }
            self.pos += 1;
            let next_min = if right_assoc { prec } else { prec + 1 };
            let right = if right_assoc {
                self.guard_depth(|p| p.parse_binary(next_min))?
            } else {
                self.parse_binary(next_min)?
            };
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat_kw("await") {
            return Ok(Expr::Await(Box::new(self.guard_depth(Self::parse_unary)?)));
        }
        if self.eat_kw("typeof") {
            return Ok(Expr::Unary {
                op: UnaryOp::Typeof,
                expr: Box::new(self.guard_depth(Self::parse_unary)?),
            });
        }
        if self.eat_kw("void") {
            return Ok(Expr::Unary {
                op: UnaryOp::Void,
                expr: Box::new(self.guard_depth(Self::parse_unary)?),
            });
        }
        if self.eat_kw("new") {
            return self.parse_postfix(true);
        }
        match self.peek() {
            Token::Minus => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(self.guard_depth(Self::parse_unary)?),
                })
            }
            Token::Plus => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: UnaryOp::Pos,
                    expr: Box::new(self.guard_depth(Self::parse_unary)?),
                })
            }
            Token::Bang => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(self.guard_depth(Self::parse_unary)?),
                })
            }
            Token::Tilde => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: UnaryOp::BitNot,
                    expr: Box::new(self.guard_depth(Self::parse_unary)?),
                })
            }
            Token::PlusPlus => {
                self.pos += 1;
                Ok(Expr::PrefixUpdate {
                    target: Box::new(self.guard_depth(Self::parse_unary)?),
                    inc: true,
                })
            }
            Token::MinusMinus => {
                self.pos += 1;
                Ok(Expr::PrefixUpdate {
                    target: Box::new(self.guard_depth(Self::parse_unary)?),
                    inc: false,
                })
            }
            _ => self.parse_postfix(false),
        }
    }

    fn parse_items(&mut self, end: Token) -> Result<Vec<ArrayItem>, String> {
        let mut items = Vec::new();
        while self.peek() != &end {
            let item = if matches!(self.peek(), Token::DotDotDot) {
                self.pos += 1;
                ArrayItem::Spread(self.parse_expr()?)
            } else {
                ArrayItem::Expr(self.parse_expr()?)
            };
            items.push(item);
            if !matches!(self.peek(), Token::Comma) {
                break;
            }
            self.pos += 1;
        }
        self.expect(&end)?;
        Ok(items)
    }

    fn parse_postfix(&mut self, mut construct: bool) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                Token::Dot => {
                    self.pos += 1;
                    let Token::Ident(prop) = self.next() else {
                        return Err("SyntaxError: expected property name after '.'".into());
                    };
                    expr = Expr::Member {
                        object: Box::new(expr),
                        prop,
                        optional: false,
                    };
                }
                Token::QuestionDot => {
                    self.pos += 1;
                    if matches!(self.peek(), Token::LBracket) {
                        self.pos += 1;
                        let index = self.parse_expr()?;
                        self.expect(&Token::RBracket)?;
                        expr = Expr::Index {
                            object: Box::new(expr),
                            index: Box::new(index),
                            optional: true,
                        };
                    } else if matches!(self.peek(), Token::LParen) {
                        self.pos += 1;
                        let args = self.parse_items(Token::RParen)?;
                        expr = Expr::Call {
                            construct: false,
                            optional: true,
                            callee: Box::new(expr),
                            args,
                        };
                    } else {
                        let Token::Ident(prop) = self.next() else {
                            return Err("SyntaxError: expected property name after '?.'".into());
                        };
                        expr = Expr::Member {
                            object: Box::new(expr),
                            prop,
                            optional: true,
                        };
                    }
                }
                Token::LBracket => {
                    self.pos += 1;
                    let index = self.parse_expr()?;
                    self.expect(&Token::RBracket)?;
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                        optional: false,
                    };
                }
                Token::LParen => {
                    self.pos += 1;
                    let args = self.parse_items(Token::RParen)?;
                    expr = Expr::Call {
                        construct: std::mem::take(&mut construct),
                        optional: false,
                        callee: Box::new(expr),
                        args,
                    };
                }
                Token::Template(_) => {
                    let Token::Template(parts) = self.next() else {
                        unreachable!();
                    };
                    let parsed = self.parse_template_parts(parts)?;
                    let mut cooked = Vec::new();
                    let mut raw = Vec::new();
                    let mut exprs = Vec::new();
                    for part in parsed {
                        match part {
                            ParsedTemplatePart::Literal { cooked: c, raw: r } => {
                                cooked.push(c);
                                raw.push(r);
                            }
                            ParsedTemplatePart::Expr(e) => exprs.push(e),
                        }
                    }
                    expr = Expr::TaggedTemplate {
                        tag: Box::new(expr),
                        cooked,
                        raw,
                        exprs,
                    };
                }
                Token::PlusPlus => {
                    self.pos += 1;
                    expr = Expr::PostfixUpdate {
                        target: Box::new(expr),
                        inc: true,
                    };
                }
                Token::MinusMinus => {
                    self.pos += 1;
                    expr = Expr::PostfixUpdate {
                        target: Box::new(expr),
                        inc: false,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_template_parts(
        &mut self,
        parts: Vec<TemplatePart>,
    ) -> Result<Vec<ParsedTemplatePart>, String> {
        let mut parsed = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                TemplatePart::Literal { cooked, raw } => {
                    parsed.push(ParsedTemplatePart::Literal { cooked, raw });
                }
                TemplatePart::Expr(src) => {
                    let toks = tokenize(&src)?;
                    let mut sub = Parser::with_depth(toks, self.depth);
                    parsed.push(ParsedTemplatePart::Expr(sub.parse_expr()?));
                }
            }
        }
        Ok(parsed)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Token::Number(n) => Ok(Expr::Number(n)),
            Token::BigInt(b) => Ok(Expr::BigInt(b)),
            Token::Str(s) => Ok(Expr::Str(s)),
            Token::Template(parts) => Ok(Expr::Template(self.parse_template_parts(parts)?)),
            Token::Regex(p, f) => Ok(Expr::Regex(p, f)),
            Token::Ident(s) => match s.as_str() {
                "true" => Ok(Expr::Bool(true)),
                "false" => Ok(Expr::Bool(false)),
                "null" => Ok(Expr::Null),
                "undefined" => Ok(Expr::Undefined),
                "function" => {
                    if let Token::Ident(_) = self.peek() {
                        self.pos += 1;
                    }
                    let params = self.parse_param_list()?;
                    let body = self.parse_block()?;
                    Ok(Expr::Arrow { params, body })
                }
                _ => Ok(Expr::Ident(s)),
            },
            Token::LParen => {
                let e = self.parse_sequence_expr()?;
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::LBracket => Ok(Expr::Array(self.parse_items(Token::RBracket)?)),
            Token::LBrace => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Token::RBrace | Token::Eof) {
                    if matches!(self.peek(), Token::DotDotDot) {
                        self.pos += 1;
                        items.push(ObjectItem::Spread(self.parse_expr()?));
                    } else {
                        // Support optional `async` modifier on shorthand methods:
                        // `{ async run(x) { ... } }` or `{ async [k](x) { ... } }`.
                        if self.is_kw("async")
                            && !matches!(
                                self.peek_at(1),
                                Token::Colon | Token::Comma | Token::RBrace | Token::LParen
                            )
                        {
                            self.pos += 1;
                        }
                        if matches!(self.peek(), Token::LBracket) {
                            self.pos += 1;
                            let key_expr = self.parse_sequence_expr()?;
                            self.expect(&Token::RBracket)?;
                            let val = if matches!(self.peek(), Token::LParen) {
                                let params = self.parse_param_list()?;
                                let body = self.parse_block()?;
                                Expr::Arrow { params, body }
                            } else {
                                self.expect(&Token::Colon)?;
                                self.parse_expr()?
                            };
                            items.push(ObjectItem::ComputedProp(key_expr, val));
                        } else {
                            let key = match self.next() {
                                Token::Ident(k) | Token::Str(k) => k,
                                Token::Number(n) => n.to_string(),
                                other => {
                                    return Err(format!(
                                        "SyntaxError: invalid object key {other:?}"
                                    ))
                                }
                            };
                            let val = if matches!(self.peek(), Token::Colon) {
                                self.pos += 1;
                                self.parse_expr()?
                            } else if matches!(self.peek(), Token::LParen) {
                                let params = self.parse_param_list()?;
                                let body = self.parse_block()?;
                                Expr::Arrow { params, body }
                            } else {
                                Expr::Ident(key.clone())
                            };
                            items.push(ObjectItem::Prop(key, val));
                        }
                    }
                    if matches!(self.peek(), Token::Comma) {
                        self.pos += 1;
                    }
                }
                self.expect(&Token::RBrace)?;
                Ok(Expr::Object(items))
            }
            other => Err(format!("SyntaxError: unexpected token {other:?}")),
        }
    }
}

// ── Evaluator ────────────────────────────────────────────────────────────────

enum EvalSignal {
    Return(JsValue),
    Break,
    Continue,
    Throw(JsValue),
    /// Unconditional host handoff — NEVER catchable by JS `try / catch / finally`!
    Observe {
        reason: String,
        data: Value,
    },
    /// Hard sandbox/host abort (step limit, child-call limit, failed `tools.invoke`).
    Fatal(String),
}

type EvalResult<T> = Result<T, EvalSignal>;

fn js_to_uint32(n: f64) -> u32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let int = n.trunc();
    int.rem_euclid(4_294_967_296.0) as u32
}

fn js_to_int32(n: f64) -> i32 {
    js_to_uint32(n) as i32
}

// A resolved location in the VM's value-based environment. Replaying an
// index expression to write a result back could dispatch a child tool twice.
struct Location {
    root: String,
    keys: Vec<String>,
}

struct Vm<'a> {
    host: &'a dyn PtcHostBridge,
    scopes: Vec<HashMap<String, JsValue>>,
    steps: usize,
    depth: usize,
    child_calls_count: AtomicUsize,
    successful_tool_calls: usize,
    call_stages: usize,
    parallel_stages: usize,
    catalog_searches: usize,
    result_reads: usize,
    retained_reads: usize,
    retained_bytes: usize,
    directory_queries: usize,
    output_bytes: usize,
    truncated_results: usize,
    child_receipts: Vec<Value>,
    kept: Vec<Value>,
    kept_bytes: usize,
    regex_cache: HashMap<(String, String), Regex>,
}

impl<'a> Vm<'a> {
    fn new(host: &'a dyn PtcHostBridge) -> Self {
        Self {
            host,
            scopes: vec![HashMap::new()],
            steps: 0,
            depth: 0,
            child_calls_count: AtomicUsize::new(0),
            successful_tool_calls: 0,
            call_stages: 0,
            parallel_stages: 0,
            catalog_searches: 0,
            result_reads: 0,
            retained_reads: 0,
            retained_bytes: 0,
            directory_queries: 0,
            output_bytes: 0,
            truncated_results: 0,
            child_receipts: Vec::new(),
            kept: Vec::new(),
            kept_bytes: 0,
            regex_cache: HashMap::new(),
        }
    }

    fn tick(&mut self) -> EvalResult<()> {
        self.charge_steps(1)
    }

    fn charge_steps(&mut self, count: usize) -> EvalResult<()> {
        let next = self.steps.saturating_add(count);
        if next > PTC_MAX_STEPS {
            self.steps = PTC_MAX_STEPS.saturating_add(1);
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox step ceiling exceeded ({PTC_MAX_STEPS} steps)"
            )));
        }
        self.steps = next;
        Ok(())
    }

    fn max_value_bytes(&self) -> usize {
        self.output_bytes.saturating_add(PTC_MAX_RESULT_BYTES)
    }

    fn range_error(&self, op: &str) -> EvalSignal {
        EvalSignal::Throw(JsValue::String(format!(
            "RangeError: {op} exceeds PTC sandbox size limit ({} bytes)",
            self.max_value_bytes()
        )))
    }

    fn check_byte_ceiling(&self, bytes: usize, op: &str) -> EvalResult<()> {
        if bytes > self.max_value_bytes() {
            return Err(self.range_error(op));
        }
        Ok(())
    }

    fn add_value_bytes(&self, val: &JsValue, total: &mut usize, op: &str) -> EvalResult<()> {
        if !val.accumulate_bytes(self.max_value_bytes(), total) {
            return Err(self.range_error(op));
        }
        Ok(())
    }

    fn check_value_bytes_iter<'b>(
        &self,
        values: impl IntoIterator<Item = &'b JsValue>,
        op: &str,
    ) -> EvalResult<()> {
        let limit = self.max_value_bytes();
        let mut total = 0usize;
        for val in values {
            if !val.accumulate_bytes(limit, &mut total) {
                return Err(self.range_error(op));
            }
        }
        Ok(())
    }

    fn push_bounded_str(&self, out: &mut String, piece: &str, op: &str) -> EvalResult<()> {
        let next = out
            .len()
            .checked_add(piece.len())
            .ok_or_else(|| self.range_error(op))?;
        self.check_byte_ceiling(next, op)?;
        out.push_str(piece);
        Ok(())
    }

    fn append_js_string(&mut self, val: &JsValue, out: &mut String, op: &str) -> EvalResult<()> {
        match val {
            JsValue::String(s) => self.push_bounded_str(out, s, op),
            JsValue::Array(items) => {
                let sep_total = items.len().saturating_sub(1);
                let next = out
                    .len()
                    .checked_add(sep_total)
                    .ok_or_else(|| self.range_error(op))?;
                self.check_byte_ceiling(next, op)?;
                for (i, item) in items.iter().enumerate() {
                    self.tick()?;
                    if i > 0 {
                        self.push_bounded_str(out, ",", op)?;
                    }
                    self.append_js_string(item, out, op)?;
                }
                Ok(())
            }
            other => self.push_bounded_str(out, &other.to_js_string(), op),
        }
    }

    fn value_to_js_string(&mut self, val: &JsValue, op: &str) -> EvalResult<String> {
        let mut out = String::new();
        self.append_js_string(val, &mut out, op)?;
        Ok(out)
    }

    fn concat_js_strings(&mut self, l: &JsValue, r: &JsValue, op: &str) -> EvalResult<String> {
        if let (JsValue::String(ls), JsValue::String(rs)) = (l, r) {
            let total = ls
                .len()
                .checked_add(rs.len())
                .ok_or_else(|| self.range_error(op))?;
            self.check_byte_ceiling(total, op)?;
            let mut out = String::with_capacity(total);
            out.push_str(ls);
            out.push_str(rs);
            return Ok(out);
        }
        let mut out = String::new();
        self.append_js_string(l, &mut out, op)?;
        self.append_js_string(r, &mut out, op)?;
        Ok(out)
    }

    fn compile_regex(&mut self, pattern: &str, flags: &str) -> EvalResult<Regex> {
        let key = (pattern.to_owned(), flags.to_owned());
        if let Some(re) = self.regex_cache.get(&key) {
            return Ok(re.clone());
        }
        let re = RegexBuilder::new(pattern)
            .case_insensitive(flags.contains('i'))
            .multi_line(flags.contains('m'))
            .size_limit(PTC_MAX_RESULT_BYTES)
            .dfa_size_limit(PTC_MAX_RESULT_BYTES)
            .build()
            .map_err(|e| EvalSignal::Throw(JsValue::String(e.to_string())))?;
        self.regex_cache.insert(key, re.clone());
        Ok(re)
    }

    fn expand_regex_replacement_bounded(
        &self,
        caps: &Captures<'_>,
        repl: &str,
        out: &mut String,
        op: &str,
    ) -> EvalResult<()> {
        let bytes = repl.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let Some(rel_dollar) = bytes[i..].iter().position(|&b| b == b'$') else {
                self.push_bounded_str(out, &repl[i..], op)?;
                break;
            };
            let dollar = i + rel_dollar;
            if dollar > i {
                self.push_bounded_str(out, &repl[i..dollar], op)?;
            }
            if dollar + 1 >= bytes.len() {
                self.push_bounded_str(out, "$", op)?;
                break;
            }
            let next = bytes[dollar + 1];
            if next == b'$' {
                self.push_bounded_str(out, "$", op)?;
                i = dollar + 2;
                continue;
            }
            let (name, end) = if next == b'{' {
                if let Some(rel_close) = bytes[dollar + 2..].iter().position(|&b| b == b'}') {
                    let close = dollar + 2 + rel_close;
                    let inner = &repl[dollar + 2..close];
                    if !inner.is_empty()
                        && inner
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        (inner, close + 1)
                    } else {
                        self.push_bounded_str(out, "$", op)?;
                        i = dollar + 1;
                        continue;
                    }
                } else {
                    self.push_bounded_str(out, "$", op)?;
                    i = dollar + 1;
                    continue;
                }
            } else if next.is_ascii_alphanumeric() || next == b'_' {
                let mut end = dollar + 2;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                (&repl[dollar + 1..end], end)
            } else {
                self.push_bounded_str(out, "$", op)?;
                i = dollar + 1;
                continue;
            };
            let matched = if name.bytes().all(|b| b.is_ascii_digit()) {
                name.parse::<usize>().ok().and_then(|idx| caps.get(idx))
            } else {
                caps.name(name)
            };
            if let Some(m) = matched {
                self.push_bounded_str(out, m.as_str(), op)?;
            }
            i = end;
        }
        Ok(())
    }

    fn define(&mut self, name: String, value: JsValue) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name, value);
        }
    }

    fn lookup(&self, name: &str) -> JsValue {
        for scope in self.scopes.iter().rev() {
            if let Some(val) = scope.get(name) {
                return val.clone();
            }
        }
        match name {
            "tools" => JsValue::HostObject("tools"),
            "catalog" => JsValue::HostObject("catalog"),
            "console" => JsValue::HostObject("console"),
            "Date" => JsValue::HostObject("Date"),
            "Set" => JsValue::HostObject("Set"),
            "Math" => JsValue::HostObject("Math"),
            "JSON" => JsValue::HostObject("JSON"),
            "Object" => JsValue::HostObject("Object"),
            "Array" => JsValue::HostObject("Array"),
            "Promise" => JsValue::HostObject("Promise"),
            "Number" => JsValue::HostObject("Number"),
            "String" => JsValue::HostObject("String"),
            "Boolean" => JsValue::HostObject("Boolean"),
            "BigInt" => JsValue::HostObject("BigInt"),
            "Infinity" => JsValue::Number(f64::INFINITY),
            "NaN" => JsValue::Number(f64::NAN),
            _ => JsValue::Undefined,
        }
    }

    fn assign_var(&mut self, name: &str, value: JsValue) {
        for scope in self.scopes.iter_mut().rev() {
            if scope.contains_key(name) {
                scope.insert(name.to_owned(), value);
                return;
            }
        }
        self.define(name.to_owned(), value);
    }

    fn snapshot_env(&self) -> HashMap<String, JsValue> {
        let mut flat = HashMap::new();
        for scope in &self.scopes {
            for (k, v) in scope {
                flat.insert(k.clone(), v.clone());
            }
        }
        flat
    }

    fn bind_pattern(&mut self, pat: &Pattern, value: JsValue) -> EvalResult<()> {
        match pat {
            Pattern::Ident(name) => {
                self.define(name.clone(), value);
                Ok(())
            }
            Pattern::Array(elems) => {
                let items: Vec<JsValue> = match value {
                    JsValue::Array(a) => a,
                    JsValue::String(s) => s.chars().map(|c| JsValue::String(c.into())).collect(),
                    _ => Vec::new(),
                };
                let mut idx = 0usize;
                for elem in elems {
                    match elem {
                        ArrayPatternElem::Hole => {
                            idx += 1;
                        }
                        ArrayPatternElem::Elem { pattern, default } => {
                            let mut val = items.get(idx).cloned().unwrap_or(JsValue::Undefined);
                            if matches!(val, JsValue::Undefined) {
                                if let Some(def_expr) = default {
                                    val = self.eval_expr(def_expr)?;
                                }
                            }
                            self.bind_pattern(pattern, val)?;
                            idx += 1;
                        }
                        ArrayPatternElem::Rest(rest_pat) => {
                            let rest = items.get(idx..).unwrap_or(&[]).to_vec();
                            self.bind_pattern(rest_pat, JsValue::Array(rest))?;
                            break;
                        }
                    }
                }
                Ok(())
            }
            Pattern::Object(elems) => {
                let map = match value {
                    JsValue::Object(m) => m,
                    _ => BTreeMap::new(),
                };
                let mut excluded = std::collections::HashSet::new();
                for elem in elems {
                    match elem {
                        ObjectPatternElem::Prop {
                            key,
                            pattern,
                            default,
                        } => {
                            let prop_key = match key {
                                ObjectPatternKey::Static(k) => k.clone(),
                                ObjectPatternKey::Computed(e) => self.eval_expr(e)?.to_js_string(),
                            };
                            let mut val = map.get(&prop_key).cloned().unwrap_or(JsValue::Undefined);
                            excluded.insert(prop_key);
                            if matches!(val, JsValue::Undefined) {
                                if let Some(def_expr) = default {
                                    val = self.eval_expr(def_expr)?;
                                }
                            }
                            self.bind_pattern(pattern, val)?;
                        }
                        ObjectPatternElem::Rest(rest_name) => {
                            let mut rest_map = BTreeMap::new();
                            let limit = self.max_value_bytes();
                            let mut total = 0usize;
                            for (k, v) in &map {
                                if excluded.contains(k) {
                                    continue;
                                }
                                self.tick()?;
                                if !check_object_entry(&rest_map, k, v, &mut total, limit) {
                                    return Err(self.range_error("Object rest destructuring"));
                                }
                                rest_map.insert(k.clone(), v.clone());
                            }
                            self.define(rest_name.clone(), JsValue::Object(rest_map));
                            break;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn exec_stmts(&mut self, stmts: &[Stmt]) -> EvalResult<()> {
        for stmt in stmts {
            self.exec_stmt(stmt)?;
        }
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> EvalResult<()> {
        self.tick()?;
        match stmt {
            Stmt::VarDecl(declarations) => {
                // Bind in declaration order in the surrounding scope, including loop initializers.
                for (pattern, init) in declarations {
                    let val = match init {
                        Some(e) => self.eval_expr(e)?,
                        None => JsValue::Undefined,
                    };
                    self.bind_pattern(pattern, val)?;
                }
                Ok(())
            }
            Stmt::FuncDecl { name, params, body } => {
                let func = JsValue::Function(JsFunc {
                    params: params.clone(),
                    body: body.clone(),
                    captured: self.snapshot_env(),
                });
                self.define(name.clone(), func);
                Ok(())
            }
            Stmt::Block(stmts) => {
                self.scopes.push(HashMap::new());
                let res = self.exec_stmts(stmts);
                self.scopes.pop();
                res
            }
            Stmt::If {
                cond,
                then_br,
                else_br,
            } => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.exec_stmt(then_br)
                } else if let Some(eb) = else_br {
                    self.exec_stmt(eb)
                } else {
                    Ok(())
                }
            }
            Stmt::While { cond, body } => {
                while self.eval_expr(cond)?.is_truthy() {
                    self.tick()?;
                    match self.exec_stmt(body) {
                        Ok(()) | Err(EvalSignal::Continue) => {}
                        Err(EvalSignal::Break) => break,
                        Err(sig) => return Err(sig),
                    }
                }
                Ok(())
            }
            Stmt::ForClassic {
                init,
                cond,
                update,
                body,
            } => {
                self.scopes.push(HashMap::new());
                let res = (|| -> EvalResult<()> {
                    if let Some(i) = init {
                        self.exec_stmt(i)?;
                    }
                    loop {
                        self.tick()?;
                        if let Some(c) = cond {
                            if !self.eval_expr(c)?.is_truthy() {
                                break;
                            }
                        }
                        match self.exec_stmt(body) {
                            Ok(()) | Err(EvalSignal::Continue) => {}
                            Err(EvalSignal::Break) => break,
                            Err(sig) => return Err(sig),
                        }
                        if let Some(u) = update {
                            self.eval_expr(u)?;
                        }
                    }
                    Ok(())
                })();
                self.scopes.pop();
                res
            }
            Stmt::ForOf {
                pattern,
                iter,
                body,
                is_in,
            } => {
                let collection = self.eval_expr(iter)?;
                if !*is_in {
                    if let JsValue::String(s) = collection {
                        for ch in s.chars() {
                            self.tick()?;
                            self.scopes.push(HashMap::new());
                            let res = self
                                .bind_pattern(pattern, JsValue::String(ch.to_string()))
                                .and_then(|()| self.exec_stmt(body));
                            self.scopes.pop();
                            match res {
                                Ok(()) | Err(EvalSignal::Continue) => {}
                                Err(EvalSignal::Break) => break,
                                Err(sig) => return Err(sig),
                            }
                        }
                        return Ok(());
                    }
                }
                let elements: Vec<JsValue> = if *is_in {
                    match collection {
                        JsValue::Object(m) => m.into_keys().map(JsValue::String).collect(),
                        JsValue::Array(a) => (0..a.len())
                            .map(|i| JsValue::String(i.to_string()))
                            .collect(),
                        _ => Vec::new(),
                    }
                } else {
                    match collection {
                        JsValue::Array(a) => a,
                        JsValue::Set(set) => set.values(),
                        _ => Vec::new(),
                    }
                };
                for item in elements {
                    self.tick()?;
                    self.scopes.push(HashMap::new());
                    let res = self
                        .bind_pattern(pattern, item)
                        .and_then(|()| self.exec_stmt(body));
                    self.scopes.pop();
                    match res {
                        Ok(()) | Err(EvalSignal::Continue) => {}
                        Err(EvalSignal::Break) => break,
                        Err(sig) => return Err(sig),
                    }
                }
                Ok(())
            }
            Stmt::Return(expr) => {
                let val = match expr {
                    Some(e) => self.eval_expr(e)?,
                    None => JsValue::Undefined,
                };
                Err(EvalSignal::Return(val))
            }
            Stmt::Throw(expr) => {
                let val = self.eval_expr(expr)?;
                Err(EvalSignal::Throw(val))
            }
            Stmt::Break => Err(EvalSignal::Break),
            Stmt::Continue => Err(EvalSignal::Continue),
            Stmt::TryCatch {
                try_body,
                catch_param,
                catch_body,
                finally_body,
            } => {
                let mut outcome = {
                    self.scopes.push(HashMap::new());
                    let r = self.exec_stmts(try_body);
                    self.scopes.pop();
                    r
                };
                // CRITICAL: `Observe` and `Fatal` unwind unconditionally through
                // `try / catch / finally` without executing catch or finally!
                if matches!(
                    outcome,
                    Err(EvalSignal::Observe { .. } | EvalSignal::Fatal(_))
                ) {
                    return outcome;
                }
                if let Err(EvalSignal::Throw(err_val)) = outcome {
                    if let Some(cb) = catch_body {
                        self.scopes.push(HashMap::new());
                        if let Some(p) = catch_param {
                            self.define(p.clone(), err_val);
                        }
                        outcome = self.exec_stmts(cb);
                        self.scopes.pop();
                        if matches!(
                            outcome,
                            Err(EvalSignal::Observe { .. } | EvalSignal::Fatal(_))
                        ) {
                            return outcome;
                        }
                    } else {
                        outcome = Err(EvalSignal::Throw(err_val));
                    }
                }
                if let Some(fb) = finally_body {
                    self.scopes.push(HashMap::new());
                    let f_res = self.exec_stmts(fb);
                    self.scopes.pop();
                    f_res?;
                }
                outcome
            }
            Stmt::Expr(expr) => {
                self.eval_expr(expr)?;
                Ok(())
            }
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> EvalResult<JsValue> {
        self.tick()?;
        match expr {
            Expr::Undefined => Ok(JsValue::Undefined),
            Expr::Null => Ok(JsValue::Null),
            Expr::Bool(b) => Ok(JsValue::Bool(*b)),
            Expr::Number(n) => Ok(JsValue::Number(*n)),
            Expr::BigInt(b) => Ok(JsValue::BigInt(*b)),
            Expr::Str(s) => Ok(JsValue::String(s.clone())),
            Expr::Regex(p, f) => {
                let mut obj = BTreeMap::new();
                obj.insert("__regex_pattern".into(), JsValue::String(p.clone()));
                obj.insert("__regex_flags".into(), JsValue::String(f.clone()));
                Ok(JsValue::Object(obj))
            }
            Expr::Template(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        ParsedTemplatePart::Literal { cooked, .. } => {
                            self.push_bounded_str(&mut out, cooked, "Template literal")?;
                        }
                        ParsedTemplatePart::Expr(sub) => {
                            let val = self.eval_expr(sub)?;
                            self.append_js_string(&val, &mut out, "Template literal")?;
                        }
                    }
                }
                Ok(JsValue::String(out))
            }
            Expr::TaggedTemplate {
                tag,
                cooked,
                raw,
                exprs,
            } => {
                let tag_val = self.eval_expr(tag)?;
                let mut subs = Vec::with_capacity(exprs.len());
                for sub in exprs {
                    subs.push(self.eval_expr(sub)?);
                }
                if matches!(tag_val, JsValue::HostObject("String.raw")) {
                    let mut out = String::new();
                    for (idx, chunk) in raw.iter().enumerate() {
                        self.tick()?;
                        self.push_bounded_str(&mut out, chunk, "String.raw")?;
                        if let Some(val) = subs.get(idx) {
                            self.append_js_string(val, &mut out, "String.raw")?;
                        }
                    }
                    return Ok(JsValue::String(out));
                }
                let strings = JsValue::Array(cooked.iter().cloned().map(JsValue::String).collect());
                let mut call_args = Vec::with_capacity(subs.len() + 1);
                call_args.push(strings);
                call_args.extend(subs);
                self.call_callable(&tag_val, call_args)
            }
            Expr::Ident(name) => {
                Self::check_global(name)?;
                Ok(self.lookup(name))
            }
            Expr::Array(items) => self.eval_items(items, true).map(JsValue::Array),
            Expr::Object(items) => {
                let mut map = BTreeMap::new();
                let limit = self.max_value_bytes();
                let mut total = 0usize;
                for item in items {
                    match item {
                        ObjectItem::Prop(k, e) => {
                            let v = self.eval_expr(e)?;
                            if !check_object_entry(&map, k, &v, &mut total, limit) {
                                return Err(self.range_error("Object literal"));
                            }
                            map.insert(k.clone(), v);
                        }
                        ObjectItem::ComputedProp(ke, ve) => {
                            let k = self.eval_expr(ke)?.to_js_string();
                            let v = self.eval_expr(ve)?;
                            if !check_object_entry(&map, &k, &v, &mut total, limit) {
                                return Err(self.range_error("Object literal"));
                            }
                            map.insert(k, v);
                        }
                        ObjectItem::Spread(e) => {
                            if let JsValue::Object(src) = self.eval_expr(e)? {
                                for (k, v) in src {
                                    self.tick()?;
                                    if !check_object_entry(&map, &k, &v, &mut total, limit) {
                                        return Err(self.range_error("Object spread"));
                                    }
                                    map.insert(k, v);
                                }
                            }
                        }
                    }
                }
                Ok(JsValue::Object(map))
            }
            Expr::Arrow { params, body } => Ok(JsValue::Function(JsFunc {
                params: params.clone(),
                body: body.clone(),
                captured: self.snapshot_env(),
            })),
            Expr::Unary { op, expr } => {
                let v = self.eval_expr(expr)?;
                match op {
                    UnaryOp::Neg => match v {
                        JsValue::BigInt(b) => Ok(JsValue::BigInt(b.wrapping_neg())),
                        other => Ok(JsValue::Number(-other.to_number())),
                    },
                    UnaryOp::Pos => Ok(JsValue::Number(v.to_number())),
                    UnaryOp::Not => Ok(JsValue::Bool(!v.is_truthy())),
                    UnaryOp::BitNot => match v {
                        JsValue::BigInt(b) => Ok(JsValue::BigInt(!b)),
                        other => Ok(JsValue::Number((!js_to_int32(other.to_number())) as f64)),
                    },
                    UnaryOp::Typeof => Ok(JsValue::String(v.type_of().to_owned())),
                    UnaryOp::Void => Ok(JsValue::Undefined),
                }
            }
            Expr::Binary { op, left, right } => self.eval_binary(*op, left, right),
            Expr::Ternary {
                cond,
                then_e,
                else_e,
            } => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.eval_expr(then_e)
                } else {
                    self.eval_expr(else_e)
                }
            }
            Expr::Assign { target, op, value } => {
                self.eval_assign(target, *op, value).map(|(v, _)| v)
            }
            Expr::PrefixUpdate { target, inc } => {
                let (cur, location) = self.eval_location(target)?;
                let delta = if *inc { 1.0 } else { -1.0 };
                let next = match &cur {
                    JsValue::BigInt(b) => {
                        JsValue::BigInt(b.wrapping_add(if *inc { 1 } else { -1 }))
                    }
                    other => JsValue::Number(other.to_number() + delta),
                };
                self.write_location(&location.ok_or_else(Self::invalid_target)?, next.clone())?;
                Ok(next)
            }
            Expr::PostfixUpdate { target, inc } => {
                let (cur, location) = self.eval_location(target)?;
                let delta = if *inc { 1.0 } else { -1.0 };
                let next = match &cur {
                    JsValue::BigInt(b) => {
                        JsValue::BigInt(b.wrapping_add(if *inc { 1 } else { -1 }))
                    }
                    other => JsValue::Number(other.to_number() + delta),
                };
                self.write_location(&location.ok_or_else(Self::invalid_target)?, next)?;
                Ok(cur)
            }
            Expr::Sequence(exprs) => {
                let mut last = JsValue::Undefined;
                for sub in exprs {
                    last = self.eval_expr(sub)?;
                }
                Ok(last)
            }
            Expr::Member {
                object,
                prop,
                optional,
            } => {
                let obj = self.eval_expr(object)?;
                if *optional && matches!(obj, JsValue::Null | JsValue::Undefined) {
                    return Ok(JsValue::Undefined);
                }
                Ok(self.get_prop(&obj, prop))
            }
            Expr::Index {
                object,
                index,
                optional,
            } => {
                let obj = self.eval_expr(object)?;
                if *optional && matches!(obj, JsValue::Null | JsValue::Undefined) {
                    return Ok(JsValue::Undefined);
                }
                let idx = self.eval_expr(index)?;
                Ok(self.get_prop(&obj, &idx.to_js_string()))
            }
            Expr::Await(inner) => {
                let val = self.eval_expr(inner)?;
                self.resolve_pending(val)
            }
            Expr::Call {
                callee,
                args,
                construct,
                optional,
            } => {
                if let (true, Expr::Ident(name)) = (construct, callee.as_ref()) {
                    match self.lookup(name) {
                        JsValue::HostObject(kind @ ("Date" | "Set")) => {
                            let args = self.eval_arguments(args)?;
                            return builtins::construct(kind, args, &mut || self.tick());
                        }
                        JsValue::HostObject("Promise") => {
                            let args = self.eval_arguments(args)?;
                            return self.construct_promise(args);
                        }
                        _ => {}
                    }
                }
                self.eval_call(callee, args, *optional)
            }
        }
    }

    fn eval_binary(&mut self, op: BinOp, left_e: &Expr, right_e: &Expr) -> EvalResult<JsValue> {
        // Short-circuit operators
        match op {
            BinOp::And => {
                let l = self.eval_expr(left_e)?;
                return if l.is_truthy() {
                    self.eval_expr(right_e)
                } else {
                    Ok(l)
                };
            }
            BinOp::Or => {
                let l = self.eval_expr(left_e)?;
                return if l.is_truthy() {
                    Ok(l)
                } else {
                    self.eval_expr(right_e)
                };
            }
            BinOp::Nullish => {
                let l = self.eval_expr(left_e)?;
                return if matches!(l, JsValue::Null | JsValue::Undefined) {
                    self.eval_expr(right_e)
                } else {
                    Ok(l)
                };
            }
            _ => {}
        }
        let l = self.eval_expr(left_e)?;
        let r = self.eval_expr(right_e)?;
        match op {
            BinOp::Add => match (&l, &r) {
                (JsValue::String(_), _) | (_, JsValue::String(_)) => Ok(JsValue::String(
                    self.concat_js_strings(&l, &r, "String concatenation")?,
                )),
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(a.wrapping_add(*b))),
                _ => Ok(JsValue::Number(l.to_number() + r.to_number())),
            },
            BinOp::Sub => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(a.wrapping_sub(*b))),
                _ => Ok(JsValue::Number(l.to_number() - r.to_number())),
            },
            BinOp::Mul => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(a.wrapping_mul(*b))),
                _ => Ok(JsValue::Number(l.to_number() * r.to_number())),
            },
            BinOp::Div => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => {
                    if *b == 0 {
                        Err(EvalSignal::Throw(JsValue::String(
                            "Division by zero".into(),
                        )))
                    } else {
                        a.checked_div(*b).map(JsValue::BigInt).ok_or_else(|| {
                            EvalSignal::Throw(JsValue::String(
                                "RangeError: BigInt division overflow".into(),
                            ))
                        })
                    }
                }
                _ => Ok(JsValue::Number(l.to_number() / r.to_number())),
            },
            BinOp::Rem => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => {
                    if *b == 0 {
                        Err(EvalSignal::Throw(JsValue::String(
                            "Division by zero".into(),
                        )))
                    } else {
                        a.checked_rem(*b).map(JsValue::BigInt).ok_or_else(|| {
                            EvalSignal::Throw(JsValue::String(
                                "RangeError: BigInt division overflow".into(),
                            ))
                        })
                    }
                }
                _ => Ok(JsValue::Number(l.to_number() % r.to_number())),
            },
            BinOp::Pow => Ok(JsValue::Number(l.to_number().powf(r.to_number()))),
            BinOp::BitOr => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(*a | *b)),
                _ => Ok(JsValue::Number(
                    (js_to_int32(l.to_number()) | js_to_int32(r.to_number())) as f64,
                )),
            },
            BinOp::BitXor => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(*a ^ *b)),
                _ => Ok(JsValue::Number(
                    (js_to_int32(l.to_number()) ^ js_to_int32(r.to_number())) as f64,
                )),
            },
            BinOp::BitAnd => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => Ok(JsValue::BigInt(*a & *b)),
                _ => Ok(JsValue::Number(
                    (js_to_int32(l.to_number()) & js_to_int32(r.to_number())) as f64,
                )),
            },
            BinOp::Shl => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => {
                    let shift = (*b).clamp(0, 127) as u32;
                    Ok(JsValue::BigInt(a.wrapping_shl(shift)))
                }
                _ => Ok(JsValue::Number(
                    (js_to_int32(l.to_number()).wrapping_shl(js_to_uint32(r.to_number()) & 0x1f))
                        as f64,
                )),
            },
            BinOp::Shr => match (&l, &r) {
                (JsValue::BigInt(a), JsValue::BigInt(b)) => {
                    let shift = (*b).clamp(0, 127) as u32;
                    Ok(JsValue::BigInt(a.wrapping_shr(shift)))
                }
                _ => Ok(JsValue::Number(
                    (js_to_int32(l.to_number()).wrapping_shr(js_to_uint32(r.to_number()) & 0x1f))
                        as f64,
                )),
            },
            BinOp::Ushr => Ok(JsValue::Number(
                (js_to_uint32(l.to_number()).wrapping_shr(js_to_uint32(r.to_number()) & 0x1f))
                    as f64,
            )),
            BinOp::StrictEq => Ok(JsValue::Bool(l.strict_eq(&r))),
            BinOp::StrictNeq => Ok(JsValue::Bool(!l.strict_eq(&r))),
            BinOp::Eq => Ok(JsValue::Bool(l.loose_eq(&r))),
            BinOp::Neq => Ok(JsValue::Bool(!l.loose_eq(&r))),
            BinOp::Lt => Ok(JsValue::Bool(cmp_values(&l, &r, |ord| ord.is_lt()))),
            BinOp::LtEq => Ok(JsValue::Bool(cmp_values(&l, &r, |ord| ord.is_le()))),
            BinOp::Gt => Ok(JsValue::Bool(cmp_values(&l, &r, |ord| ord.is_gt()))),
            BinOp::GtEq => Ok(JsValue::Bool(cmp_values(&l, &r, |ord| ord.is_ge()))),
            BinOp::In => {
                let key = l.to_js_string();
                let found = match r {
                    JsValue::Object(m) => m.contains_key(&key),
                    JsValue::Array(a) => key.parse::<usize>().is_ok_and(|i| i < a.len()),
                    _ => false,
                };
                Ok(JsValue::Bool(found))
            }
            BinOp::And | BinOp::Or | BinOp::Nullish => Err(EvalSignal::Fatal(
                "short-circuit binary operator reached eager evaluator".into(),
            )),
        }
    }

    fn invalid_target() -> EvalSignal {
        EvalSignal::Fatal(
            "Invalid assignment target: expected a variable or existing object/array path".into(),
        )
    }

    fn eval_location(&mut self, expr: &Expr) -> EvalResult<(JsValue, Option<Location>)> {
        match expr {
            Expr::Ident(name) => Ok((
                self.eval_expr(expr)?,
                Some(Location {
                    root: name.clone(),
                    keys: Vec::new(),
                }),
            )),
            Expr::Member {
                object,
                optional,
                prop,
            } => {
                self.tick()?;
                let (obj, mut location) = self.eval_location(object)?;
                if *optional && matches!(obj, JsValue::Null | JsValue::Undefined) {
                    return Ok((JsValue::Undefined, None));
                }
                let key = prop.clone();
                let value = self.get_prop(&obj, &key);
                let writable = match &obj {
                    JsValue::Object(_) => true,
                    JsValue::Array(a) => Self::index(&key).is_some_and(|i| i <= a.len()),
                    _ => false,
                };
                if !writable {
                    return Ok((value, None));
                }
                if let Some(loc) = &mut location {
                    loc.keys.push(key);
                }
                Ok((value, location))
            }
            Expr::Index {
                object,
                optional,
                index,
            } => {
                self.tick()?;
                let (obj, mut location) = self.eval_location(object)?;
                if *optional && matches!(obj, JsValue::Null | JsValue::Undefined) {
                    return Ok((JsValue::Undefined, None));
                }
                let key = self.eval_expr(index)?.to_js_string();
                let value = self.get_prop(&obj, &key);
                // A read may yield undefined, but an assignment must reject a
                // missing parent or unsupported array key before evaluating its RHS.
                let writable = match &obj {
                    JsValue::Object(_) => true,
                    JsValue::Array(a) => Self::index(&key).is_some_and(|i| i <= a.len()),
                    _ => false,
                };
                if !writable {
                    return Ok((value, None));
                }
                if let Some(loc) = &mut location {
                    loc.keys.push(key);
                }
                Ok((value, location))
            }
            Expr::Assign { target, op, value } => {
                self.tick()?;
                self.eval_assign(target, *op, value)
            }
            _ => Ok((self.eval_expr(expr)?, None)),
        }
    }

    fn write_location(&mut self, loc: &Location, value: JsValue) -> EvalResult<()> {
        if loc.keys.is_empty() {
            self.assign_var(&loc.root, value);
            return Ok(());
        }
        let mut slot = self
            .scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(&loc.root))
            .ok_or_else(Self::invalid_target)?;
        for (pos, key) in loc.keys.iter().enumerate() {
            let leaf = pos + 1 == loc.keys.len();
            slot = match slot {
                JsValue::Object(map) => {
                    if leaf {
                        map.entry(key.clone()).or_insert(JsValue::Undefined)
                    } else {
                        map.get_mut(key).ok_or_else(Self::invalid_target)?
                    }
                }
                JsValue::Array(arr) => {
                    let idx = Self::index(key).ok_or_else(Self::invalid_target)?;
                    if leaf && idx == arr.len() {
                        arr.push(JsValue::Undefined);
                    }
                    arr.get_mut(idx).ok_or_else(Self::invalid_target)?
                }
                _ => return Err(Self::invalid_target()),
            };
        }
        *slot = value;
        Ok(())
    }

    fn eval_assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
    ) -> EvalResult<(JsValue, Option<Location>)> {
        let (cur, location) = self.eval_location(target)?;
        let loc = location.ok_or_else(Self::invalid_target)?;
        // Short-circuit logical assignments: never evaluate RHS or mutate when skipped.
        match op {
            AssignOp::And if !cur.is_truthy() => return Ok((cur, Some(loc))),
            AssignOp::Or if cur.is_truthy() => return Ok((cur, Some(loc))),
            AssignOp::Nullish if !matches!(cur, JsValue::Null | JsValue::Undefined) => {
                return Ok((cur, Some(loc)));
            }
            _ => {}
        }
        let rhs = self.eval_expr(value)?;
        let next = match op {
            AssignOp::Set | AssignOp::And | AssignOp::Or | AssignOp::Nullish => rhs,
            AssignOp::Add => match (&cur, &rhs) {
                (JsValue::String(_), _) | (_, JsValue::String(_)) => {
                    JsValue::String(self.concat_js_strings(&cur, &rhs, "String concatenation")?)
                }
                (JsValue::BigInt(a), JsValue::BigInt(b)) => JsValue::BigInt(a.wrapping_add(*b)),
                _ => JsValue::Number(cur.to_number() + rhs.to_number()),
            },
            AssignOp::Sub => JsValue::Number(cur.to_number() - rhs.to_number()),
            AssignOp::Mul => JsValue::Number(cur.to_number() * rhs.to_number()),
            AssignOp::Div => JsValue::Number(cur.to_number() / rhs.to_number()),
            AssignOp::Rem => JsValue::Number(cur.to_number() % rhs.to_number()),
            AssignOp::BitOr => JsValue::Number(
                (js_to_int32(cur.to_number()) | js_to_int32(rhs.to_number())) as f64,
            ),
            AssignOp::BitAnd => JsValue::Number(
                (js_to_int32(cur.to_number()) & js_to_int32(rhs.to_number())) as f64,
            ),
            AssignOp::BitXor => JsValue::Number(
                (js_to_int32(cur.to_number()) ^ js_to_int32(rhs.to_number())) as f64,
            ),
            AssignOp::Shl => JsValue::Number(
                (js_to_int32(cur.to_number()).wrapping_shl(js_to_uint32(rhs.to_number()) & 0x1f))
                    as f64,
            ),
            AssignOp::Shr => JsValue::Number(
                (js_to_int32(cur.to_number()).wrapping_shr(js_to_uint32(rhs.to_number()) & 0x1f))
                    as f64,
            ),
            AssignOp::Ushr => JsValue::Number(
                (js_to_uint32(cur.to_number()).wrapping_shr(js_to_uint32(rhs.to_number()) & 0x1f))
                    as f64,
            ),
        };
        self.write_location(&loc, next.clone())?;
        Ok((next, Some(loc)))
    }

    fn index(key: &str) -> Option<usize> {
        if key.starts_with('+') || (key.len() > 1 && key.starts_with('0')) {
            return None;
        }
        key.parse().ok()
    }

    fn get_prop(&self, obj: &JsValue, prop: &str) -> JsValue {
        match obj {
            JsValue::HostObject("String") if prop == "raw" => JsValue::HostObject("String.raw"),
            JsValue::Object(m) => m.get(prop).cloned().unwrap_or(JsValue::Undefined),
            JsValue::Set(set) if prop == "size" => JsValue::Number(set.len() as f64),
            JsValue::Array(a) if prop == "length" => JsValue::Number(a.len() as f64),
            JsValue::String(s) if prop == "length" => JsValue::Number(s.chars().count() as f64),
            JsValue::Array(a) => Self::index(prop)
                .and_then(|i| a.get(i))
                .cloned()
                .unwrap_or(JsValue::Undefined),
            JsValue::String(s) => Self::index(prop)
                .and_then(|i| s.chars().nth(i))
                .map(|c| JsValue::String(c.to_string()))
                .unwrap_or(JsValue::Undefined),
            _ => JsValue::Undefined,
        }
    }

    fn execute_one_child(
        &mut self,
        name: &str,
        args: &Value,
        mode: PendingMode,
    ) -> EvalResult<JsValue> {
        let idx = self.child_calls_count.fetch_add(1, Ordering::SeqCst);
        if idx >= PTC_MAX_CHILD_CALLS {
            return Err(EvalSignal::Fatal(format!(
                "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
            )));
        }
        self.call_stages += 1;
        self.host.on_child_start(name, args, idx);
        let outcome = self.host.invoke_tool(name, args, idx);
        self.host.on_child_finish(&outcome, idx);
        self.settle_child(mode, outcome)
    }

    /// The VM owns all receipts. Worker threads return their outcomes to this
    /// single writer in request order, including siblings after a failed invoke.
    fn settle_child(&mut self, mode: PendingMode, outcome: PtcChildOutcome) -> EvalResult<JsValue> {
        self.output_bytes = self.output_bytes.saturating_add(outcome.output.len());
        self.successful_tool_calls += usize::from(!outcome.is_error);
        let mut receipt = json!({
            "call_id": outcome.call_id,
            "name": outcome.name,
            "status": if outcome.is_error { "error" } else { "ok" },
            "is_error": outcome.is_error,
        });
        // Move the complete result into the receipt. Do not clone a potentially
        // large string just to serialize it back into a JSON value.
        receipt["output"] = Value::String(outcome.output);
        let output = receipt["output"].as_str().unwrap_or_default();
        let (result, signal) = match mode {
            PendingMode::Call => (Ok(JsValue::from_serde(&receipt)), raw_source_signal(output)),
            PendingMode::Invoke if outcome.is_error => (
                Err(EvalSignal::Fatal(format!(
                    "Child tool '{}' failed: {}",
                    outcome.name, output
                ))),
                raw_source_signal(output),
            ),
            PendingMode::Invoke => {
                let (value, signal) = decode_tool_output_with_signal(output);
                (Ok(value), signal)
            }
        };
        self.truncated_results += usize::from(signal == Some("truncated"));
        if let Some(signal) = signal.filter(|_| !outcome.is_error) {
            // Derived from a host result only. Keep it out of tools.call's guest
            // receipt and never infer a complete source from an absent flag.
            receipt["sourceSignal"] = json!(signal);
        }
        self.child_receipts.push(receipt);
        result
    }

    fn resolve_pending(&mut self, val: JsValue) -> EvalResult<JsValue> {
        match val {
            JsValue::PendingCall { name, args, mode } => self.execute_one_child(&name, &args, mode),
            JsValue::PendingSearch(args) => self.run_catalog_search(&args),
            JsValue::Promise(state) => match *state {
                PromiseState::Fulfilled(inner) => self.resolve_pending(inner),
                PromiseState::Rejected(reason) => Err(EvalSignal::Throw(reason)),
            },
            other => Ok(other),
        }
    }

    fn run_catalog_search(&mut self, args: &Value) -> EvalResult<JsValue> {
        if self.catalog_searches >= PTC_MAX_CATALOG_SEARCHES {
            return Err(EvalSignal::Fatal(format!(
                "PTC catalog.search limit exceeded (max {PTC_MAX_CATALOG_SEARCHES})"
            )));
        }
        self.catalog_searches += 1;
        let res = self.host.search_catalog(args);
        self.host.on_catalog_search(args, &res);
        Ok(JsValue::from_serde(&res))
    }

    fn resolve_promise_all(&mut self, items: Vec<JsValue>) -> EvalResult<JsValue> {
        // Check whether all pending items are read-only tool calls so we can
        // execute them concurrently in scoped threads without mutating shared VM state.
        let all_parallelizable = items.iter().all(|item| match item {
            JsValue::PendingCall { name, .. } => self.host.is_read_only(name),
            JsValue::PendingSearch(_) => false,
            _ => true,
        });

        let pending_count = items
            .iter()
            .filter(|i| matches!(i, JsValue::PendingCall { .. }))
            .count();

        if all_parallelizable && pending_count > 1 {
            let base_idx = self
                .child_calls_count
                .fetch_add(pending_count, Ordering::SeqCst);
            if base_idx.saturating_add(pending_count) > PTC_MAX_CHILD_CALLS {
                return Err(EvalSignal::Fatal(format!(
                    "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
                )));
            }
            self.call_stages += 1;
            self.parallel_stages += 1;
            let mut slots: Vec<Option<JsValue>> = vec![None; items.len()];
            let mut work: Vec<(usize, String, Value, PendingMode, usize)> = Vec::new();
            let mut seq = 0usize;
            for (pos, item) in items.into_iter().enumerate() {
                match item {
                    JsValue::PendingCall { name, args, mode } => {
                        work.push((pos, name, args, mode, base_idx + seq));
                        seq += 1;
                    }
                    JsValue::Promise(state) => match *state {
                        PromiseState::Fulfilled(v) => slots[pos] = Some(v),
                        PromiseState::Rejected(reason) => return Err(EvalSignal::Throw(reason)),
                    },
                    other => slots[pos] = Some(other),
                }
            }
            let host = self.host;
            let results: Vec<(usize, PendingMode, PtcChildOutcome)> = std::thread::scope(|s| {
                let handles: Vec<_> = work
                    .into_iter()
                    .map(|(pos, name, args, mode, call_idx)| {
                        let task_name = name.clone();
                        let handle = s.spawn(move || {
                            host.on_child_start(&task_name, &args, call_idx);
                            let outcome = host.invoke_tool(&task_name, &args, call_idx);
                            host.on_child_finish(&outcome, call_idx);
                            outcome
                        });
                        (pos, name, mode, call_idx, handle)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(pos, name, mode, call_idx, handle)| {
                        let outcome = handle.join().unwrap_or_else(|_| PtcChildOutcome {
                            call_id: format!("ptc-panic-{call_idx}"),
                            name,
                            output: "PTC parallel child thread panicked".into(),
                            is_error: true,
                            read_only: true,
                        });
                        (pos, mode, outcome)
                    })
                    .collect()
            });
            let mut first_error = None;
            for (pos, mode, outcome) in results {
                match self.settle_child(mode, outcome) {
                    Ok(value) => slots[pos] = Some(value),
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            return Ok(JsValue::Array(
                slots
                    .into_iter()
                    .map(|s| s.unwrap_or(JsValue::Undefined))
                    .collect(),
            ));
        }

        // Sequential fallback (mutating tools or mixed promises).
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(self.resolve_pending(item)?);
        }
        Ok(JsValue::Array(out))
    }

    fn construct_promise(&mut self, args: Vec<JsValue>) -> EvalResult<JsValue> {
        let Some(executor) = args.into_iter().next() else {
            return Err(EvalSignal::Fatal(
                "TypeError: Promise resolver is not a function".into(),
            ));
        };
        if !matches!(
            executor,
            JsValue::Function(_) | JsValue::PromiseSettler { .. }
        ) {
            return Err(EvalSignal::Fatal(
                "TypeError: Promise resolver is not a function".into(),
            ));
        }
        let state = std::rc::Rc::new(std::cell::RefCell::new(None));
        let resolve = JsValue::PromiseSettler {
            state: std::rc::Rc::clone(&state),
            kind: PromiseSettlerKind::Resolve,
        };
        let reject = JsValue::PromiseSettler {
            state: std::rc::Rc::clone(&state),
            kind: PromiseSettlerKind::Reject,
        };
        match self.call_callable(&executor, vec![resolve, reject]) {
            Ok(_) => {}
            Err(EvalSignal::Throw(err)) => {
                let mut slot = state.borrow_mut();
                if slot.is_none() {
                    *slot = Some(PromiseState::Rejected(err));
                }
            }
            Err(sig) => return Err(sig),
        }
        let settled = state.borrow_mut().take().ok_or_else(|| {
            EvalSignal::Fatal(
                "Promise executor must resolve or reject synchronously inside PTC sandbox".into(),
            )
        })?;
        Ok(JsValue::Promise(Box::new(settled)))
    }

    fn resolve_promise_all_settled(&mut self, items: Vec<JsValue>) -> EvalResult<JsValue> {
        let all_parallelizable = items.iter().all(|item| match item {
            JsValue::PendingCall { name, .. } => self.host.is_read_only(name),
            JsValue::PendingSearch(_) => false,
            _ => true,
        });
        let pending_count = items
            .iter()
            .filter(|i| matches!(i, JsValue::PendingCall { .. }))
            .count();

        let make_fulfilled = |value: JsValue| {
            let mut m = BTreeMap::new();
            m.insert("status".into(), JsValue::String("fulfilled".into()));
            m.insert("value".into(), value);
            JsValue::Object(m)
        };
        let make_rejected = |reason: JsValue| {
            let mut m = BTreeMap::new();
            m.insert("status".into(), JsValue::String("rejected".into()));
            m.insert("reason".into(), reason);
            JsValue::Object(m)
        };

        if all_parallelizable && pending_count > 1 {
            let base_idx = self
                .child_calls_count
                .fetch_add(pending_count, Ordering::SeqCst);
            if base_idx.saturating_add(pending_count) > PTC_MAX_CHILD_CALLS {
                return Err(EvalSignal::Fatal(format!(
                    "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
                )));
            }
            self.call_stages += 1;
            self.parallel_stages += 1;
            let mut slots: Vec<Option<JsValue>> = vec![None; items.len()];
            let mut work: Vec<(usize, String, Value, PendingMode, usize)> = Vec::new();
            let mut seq = 0usize;
            for (pos, item) in items.into_iter().enumerate() {
                match item {
                    JsValue::PendingCall { name, args, mode } => {
                        work.push((pos, name, args, mode, base_idx + seq));
                        seq += 1;
                    }
                    JsValue::Promise(state) => match *state {
                        PromiseState::Fulfilled(v) => slots[pos] = Some(make_fulfilled(v)),
                        PromiseState::Rejected(r) => slots[pos] = Some(make_rejected(r)),
                    },
                    other => slots[pos] = Some(make_fulfilled(other)),
                }
            }
            let host = self.host;
            let results: Vec<(usize, PendingMode, PtcChildOutcome)> = std::thread::scope(|s| {
                let handles: Vec<_> = work
                    .into_iter()
                    .map(|(pos, name, args, mode, call_idx)| {
                        let task_name = name.clone();
                        let handle = s.spawn(move || {
                            host.on_child_start(&task_name, &args, call_idx);
                            let outcome = host.invoke_tool(&task_name, &args, call_idx);
                            host.on_child_finish(&outcome, call_idx);
                            outcome
                        });
                        (pos, name, mode, call_idx, handle)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(pos, name, mode, call_idx, handle)| {
                        let outcome = handle.join().unwrap_or_else(|_| PtcChildOutcome {
                            call_id: format!("ptc-panic-{call_idx}"),
                            name,
                            output: "PTC parallel child thread panicked".into(),
                            is_error: true,
                            read_only: true,
                        });
                        (pos, mode, outcome)
                    })
                    .collect()
            });
            let mut first_fatal = None;
            for (pos, mode, outcome) in results {
                match self.settle_child(mode, outcome) {
                    Ok(value) => slots[pos] = Some(make_fulfilled(value)),
                    Err(EvalSignal::Throw(reason)) => slots[pos] = Some(make_rejected(reason)),
                    Err(fatal) => {
                        first_fatal.get_or_insert(fatal);
                    }
                }
            }
            if let Some(fatal) = first_fatal {
                return Err(fatal);
            }
            return Ok(JsValue::Array(
                slots
                    .into_iter()
                    .map(|s| s.unwrap_or(JsValue::Undefined))
                    .collect(),
            ));
        }

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            self.tick()?;
            match self.resolve_pending(item) {
                Ok(v) => out.push(make_fulfilled(v)),
                Err(EvalSignal::Throw(reason)) => out.push(make_rejected(reason)),
                Err(sig) => return Err(sig),
            }
        }
        Ok(JsValue::Array(out))
    }

    fn eval_string_raw(&mut self, args: Vec<JsValue>) -> EvalResult<JsValue> {
        let Some(template) = args.first() else {
            return Err(EvalSignal::Throw(JsValue::String(
                "TypeError: Cannot convert undefined or null to object".into(),
            )));
        };
        let raw_val = match template {
            JsValue::Object(m) => m.get("raw").cloned().unwrap_or(JsValue::Undefined),
            JsValue::Array(_) => template.clone(),
            _ => {
                return Err(EvalSignal::Throw(JsValue::String(
                    "TypeError: String.raw requires an object with a raw property".into(),
                )));
            }
        };
        let raw_chunks: Vec<String> = match raw_val {
            JsValue::Array(items) => {
                let mut chunks = Vec::with_capacity(items.len());
                for item in &items {
                    self.tick()?;
                    chunks.push(self.value_to_js_string(item, "String.raw")?);
                }
                chunks
            }
            JsValue::String(s) => s.chars().map(|c| c.to_string()).collect(),
            _ => {
                return Err(EvalSignal::Throw(JsValue::String(
                    "TypeError: String.raw template.raw must be an array or string".into(),
                )));
            }
        };
        let mut out = String::new();
        for (idx, chunk) in raw_chunks.iter().enumerate() {
            self.tick()?;
            self.push_bounded_str(&mut out, chunk, "String.raw")?;
            if idx + 1 < raw_chunks.len() {
                if let Some(sub) = args.get(idx + 1) {
                    self.append_js_string(sub, &mut out, "String.raw")?;
                }
            }
        }
        Ok(JsValue::String(out))
    }

    fn call_callable(&mut self, callee: &JsValue, args: Vec<JsValue>) -> EvalResult<JsValue> {
        match callee {
            JsValue::Function(f) => self.call_user_fn(f, args),
            JsValue::HostObject("String.raw") => self.eval_string_raw(args),
            JsValue::PromiseSettler { state, kind } => {
                let mut slot = state.borrow_mut();
                if slot.is_none() {
                    let arg = args.into_iter().next().unwrap_or(JsValue::Undefined);
                    *slot = Some(match kind {
                        PromiseSettlerKind::Resolve => match arg {
                            JsValue::Promise(inner) => *inner,
                            other => PromiseState::Fulfilled(other),
                        },
                        PromiseSettlerKind::Reject => PromiseState::Rejected(arg),
                    });
                }
                Ok(JsValue::Undefined)
            }
            _ => Err(EvalSignal::Fatal(
                "TypeError: callee is not a function".into(),
            )),
        }
    }

    fn call_user_fn(&mut self, func: &JsFunc, args: Vec<JsValue>) -> EvalResult<JsValue> {
        if self.depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal("PTC maximum call depth exceeded".into()));
        }
        self.depth += 1;
        let saved_scopes = std::mem::replace(&mut self.scopes, vec![func.captured.clone()]);
        self.scopes.push(HashMap::new());
        let res = (|| {
            let mut args = args.into_iter();
            for param in &func.params {
                if param.rest {
                    let rest_vals: Vec<JsValue> = args.by_ref().collect();
                    self.bind_pattern(&param.pattern, JsValue::Array(rest_vals))?;
                    break;
                }
                let mut value = args.next().unwrap_or(JsValue::Undefined);
                if matches!(value, JsValue::Undefined) {
                    if let Some(expr) = &param.default {
                        value = self.eval_expr(expr)?;
                    }
                }
                self.bind_pattern(&param.pattern, value)?;
            }
            self.exec_stmts(&func.body)
        })();
        self.scopes = saved_scopes;
        self.depth -= 1;
        match res {
            Ok(()) => Ok(JsValue::Undefined),
            Err(EvalSignal::Return(v)) => Ok(v),
            Err(sig) => Err(sig),
        }
    }

    fn check_global(name: &str) -> EvalResult<()> {
        if matches!(
            name,
            "require"
                | "import"
                | "process"
                | "Deno"
                | "Bun"
                | "globalThis"
                | "eval"
                | "Function"
                | "fetch"
                | "setTimeout"
                | "setInterval"
        ) {
            return Err(EvalSignal::Fatal(format!(
                "SecurityError: '{name}' is unavailable inside PTC sandbox; use tools.* instead"
            )));
        }
        Ok(())
    }

    // Evaluate a spread just once at its position, with the same accounting
    // for arrays and calls. A failed iteration must stop later effects.
    fn eval_items(&mut self, items: &[ArrayItem], account_list: bool) -> EvalResult<Vec<JsValue>> {
        let mut out = Vec::with_capacity(items.len());
        let mut total = 0usize;
        for item in items {
            let spread = match item {
                ArrayItem::Expr(e) => {
                    let val = self.eval_expr(e)?;
                    if account_list {
                        self.add_value_bytes(&val, &mut total, "Array literal")?;
                    }
                    out.push(val);
                    continue;
                }
                ArrayItem::Spread(e) => self.eval_expr(e)?,
            };
            let mut push = |v| {
                self.tick()?;
                self.add_value_bytes(&v, &mut total, "Array spread")?;
                out.push(v);
                Ok(())
            };
            match spread {
                JsValue::Array(a) => a.into_iter().try_for_each(push)?,
                JsValue::Set(s) => s.for_each_value(&mut push)?,
                JsValue::String(s) => s
                    .chars()
                    .try_for_each(|c| push(JsValue::String(c.into())))?,
                _ => {
                    return Err(EvalSignal::Throw(JsValue::String(
                        "TypeError: spread requires an iterable".into(),
                    )))
                }
            }
        }
        Ok(out)
    }

    fn eval_arguments(&mut self, args: &[ArrayItem]) -> EvalResult<Vec<JsValue>> {
        let expanded = args.iter().any(|arg| matches!(arg, ArrayItem::Spread(_)));
        self.eval_items(args, expanded)
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        arg_exprs: &[ArrayItem],
        optional_call: bool,
    ) -> EvalResult<JsValue> {
        // Member call: `recv.method(args...)` or `recv.method?.(args...)`
        if let Expr::Member {
            object,
            prop,
            optional,
        } = callee
        {
            let (recv, location) = self.eval_location(object)?;
            if *optional && matches!(recv, JsValue::Null | JsValue::Undefined) {
                return Ok(JsValue::Undefined);
            }
            // If `recv` is an ordinary object storing a closure (or nullish for `?.()`),
            // check before evaluating arguments so optional calls short-circuit cleanly.
            if let JsValue::Object(ref map) = recv {
                match map.get(prop) {
                    Some(JsValue::Function(f)) => {
                        let func = f.clone();
                        let args = self.eval_arguments(arg_exprs)?;
                        return self.call_user_fn(&func, args);
                    }
                    Some(
                        callable @ (JsValue::PromiseSettler { .. }
                        | JsValue::HostObject("String.raw")),
                    ) => {
                        let callable = callable.clone();
                        let args = self.eval_arguments(arg_exprs)?;
                        return self.call_callable(&callable, args);
                    }
                    None | Some(JsValue::Null | JsValue::Undefined) if optional_call => {
                        return Ok(JsValue::Undefined);
                    }
                    _ => {}
                }
            }
            let args = self.eval_arguments(arg_exprs)?;
            return self.eval_method_call(location, recv, prop, args);
        }

        // Direct global / closure call (`fn(args)` or `fn?.(args)`)
        if let Expr::Ident(name) = callee {
            // Resolve the capability before evaluating effectful arguments.
            Self::check_global(name)?;
            let is_builtin_fn = matches!(
                name.as_str(),
                "String"
                    | "Number"
                    | "Boolean"
                    | "BigInt"
                    | "parseInt"
                    | "parseFloat"
                    | "isNaN"
                    | "isFinite"
                    | "Error"
                    | "RegExp"
            );
            if !is_builtin_fn {
                let val = self.lookup(name);
                if optional_call && matches!(val, JsValue::Null | JsValue::Undefined) {
                    return Ok(JsValue::Undefined);
                }
                let args = self.eval_arguments(arg_exprs)?;
                if matches!(
                    val,
                    JsValue::Function(_)
                        | JsValue::PromiseSettler { .. }
                        | JsValue::HostObject("String.raw")
                ) {
                    return self.call_callable(&val, args);
                }
                return Err(EvalSignal::Fatal(format!(
                    "TypeError: {name} is not a function"
                )));
            }
            let args = self.eval_arguments(arg_exprs)?;
            match name.as_str() {
                "String" => {
                    let s = match args.first() {
                        Some(v) => self.value_to_js_string(v, "String")?,
                        None => String::new(),
                    };
                    return Ok(JsValue::String(s));
                }
                "Number" => {
                    return Ok(JsValue::Number(
                        args.first().map(JsValue::to_number).unwrap_or(0.0),
                    ));
                }
                "Boolean" => {
                    return Ok(JsValue::Bool(args.first().is_some_and(JsValue::is_truthy)));
                }
                "BigInt" => {
                    let v = args.first().unwrap_or(&JsValue::Number(0.0));
                    let bi = match v {
                        JsValue::BigInt(b) => *b,
                        JsValue::Number(n) if n.is_finite() => *n as i128,
                        JsValue::String(s) => s
                            .trim()
                            .parse::<i128>()
                            .map_err(|e| EvalSignal::Throw(JsValue::String(e.to_string())))?,
                        JsValue::Bool(b) => i128::from(*b),
                        _ => {
                            return Err(EvalSignal::Throw(JsValue::String(
                                "Cannot convert value to BigInt".into(),
                            )))
                        }
                    };
                    return Ok(JsValue::BigInt(bi));
                }
                "parseInt" => {
                    let s = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let radix = args.get(1).map_or(0.0, JsValue::to_number);
                    return Ok(JsValue::Number(js_parse_int(&s, radix)));
                }
                "parseFloat" => {
                    let s = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    return Ok(JsValue::Number(s.trim().parse::<f64>().unwrap_or(f64::NAN)));
                }
                "isNaN" => {
                    return Ok(JsValue::Bool(
                        args.first().is_none_or(|v| v.to_number().is_nan()),
                    ));
                }
                "isFinite" => {
                    return Ok(JsValue::Bool(
                        args.first().is_some_and(|v| v.to_number().is_finite()),
                    ));
                }
                "Error" => {
                    let msg = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let mut map = BTreeMap::new();
                    map.insert("message".into(), JsValue::String(msg));
                    return Ok(JsValue::Object(map));
                }
                "RegExp" => {
                    let pat = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let flags = args.get(1).map(JsValue::to_js_string).unwrap_or_default();
                    let mut map = BTreeMap::new();
                    map.insert("__regex_pattern".into(), JsValue::String(pat));
                    map.insert("__regex_flags".into(), JsValue::String(flags));
                    return Ok(JsValue::Object(map));
                }
                _ => unreachable!(),
            }
        }

        // Resolve a computed receiver and key once, before arguments. A host
        // namespace has no ordinary properties for get_index to look up.
        let func_val = if let Expr::Index {
            object,
            index,
            optional,
        } = callee
        {
            self.tick()?; // Charge the index expression, as in eval_expr.
            let recv = self.eval_expr(object)?;
            if *optional && matches!(recv, JsValue::Null | JsValue::Undefined) {
                return Ok(JsValue::Undefined);
            }
            let key = self.eval_expr(index)?;
            if matches!(recv, JsValue::HostObject("tools")) {
                let args = self.eval_arguments(arg_exprs)?;
                return self.eval_tools_method(&key.to_js_string(), args);
            }
            self.get_prop(&recv, &key.to_js_string())
        } else {
            self.eval_expr(callee)?
        };
        if optional_call && matches!(func_val, JsValue::Null | JsValue::Undefined) {
            return Ok(JsValue::Undefined);
        }
        let args = self.eval_arguments(arg_exprs)?;
        self.call_callable(&func_val, args)
    }

    fn eval_method_call(
        &mut self,
        location: Option<Location>,
        recv: JsValue,
        method: &str,
        args: Vec<JsValue>,
    ) -> EvalResult<JsValue> {
        match recv {
            JsValue::HostObject("tools") => self.eval_tools_method(method, args),
            JsValue::Number(n) if method == "toFixed" => builtins::to_fixed(n, args.first()),
            JsValue::HostObject("catalog") => match method {
                "search" => {
                    let payload = args
                        .first()
                        .map(JsValue::to_serde)
                        .transpose()
                        .map_err(EvalSignal::Fatal)?
                        .unwrap_or_else(|| json!({}));
                    Ok(JsValue::PendingSearch(payload))
                }
                _ => Err(EvalSignal::Fatal(format!(
                    "TypeError: catalog.{method} is not a function"
                ))),
            },
            JsValue::HostObject("console") => match method {
                "log" | "warn" | "error" | "info" | "debug" => Ok(JsValue::Undefined),
                _ => Err(EvalSignal::Fatal(format!(
                    "TypeError: console.{method} is not a function"
                ))),
            },
            JsValue::HostObject("Date") if method == "now" => {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as f64)
                    .unwrap_or(0.0);
                Ok(JsValue::Number(now_ms))
            }
            JsValue::HostObject("Date") if method == "parse" => Ok(JsValue::Number(
                JsDate::parse(&args.first().map(JsValue::to_js_string).unwrap_or_default())
                    .millis(),
            )),
            JsValue::HostObject("Date") if method == "UTC" => {
                Ok(JsValue::Number(JsDate::utc(&args).millis()))
            }
            JsValue::Date(date) => {
                let mut value = date.get();
                let out = value.method(method, &args)?;
                date.set(value);
                Ok(out)
            }
            JsValue::Set(set) => set.method(method, args),
            JsValue::HostObject("Promise") => match method {
                "all" => {
                    let JsValue::Array(items) = args
                        .into_iter()
                        .next()
                        .unwrap_or(JsValue::Array(Vec::new()))
                    else {
                        return Err(EvalSignal::Fatal("Promise.all requires an array".into()));
                    };
                    self.resolve_promise_all(items)
                }
                "allSettled" => {
                    let JsValue::Array(items) = args
                        .into_iter()
                        .next()
                        .unwrap_or(JsValue::Array(Vec::new()))
                    else {
                        return Err(EvalSignal::Fatal(
                            "Promise.allSettled requires an array".into(),
                        ));
                    };
                    self.resolve_promise_all_settled(items)
                }
                "race" => {
                    let JsValue::Array(items) = args
                        .into_iter()
                        .next()
                        .unwrap_or(JsValue::Array(Vec::new()))
                    else {
                        return Err(EvalSignal::Fatal("Promise.race requires an array".into()));
                    };
                    match items.into_iter().next() {
                        Some(first) => self.resolve_pending(first),
                        None => Err(EvalSignal::Fatal(
                            "Promise.race requires at least one item inside PTC sandbox".into(),
                        )),
                    }
                }
                "any" => {
                    let JsValue::Array(items) = args
                        .into_iter()
                        .next()
                        .unwrap_or(JsValue::Array(Vec::new()))
                    else {
                        return Err(EvalSignal::Fatal("Promise.any requires an array".into()));
                    };
                    let mut rejections = Vec::new();
                    for item in items {
                        self.tick()?;
                        match self.resolve_pending(item) {
                            Ok(v) => return Ok(v),
                            Err(EvalSignal::Throw(reason)) => rejections.push(reason),
                            Err(sig) => return Err(sig),
                        }
                    }
                    Err(EvalSignal::Throw(JsValue::String(
                        "AggregateError: All promises were rejected".into(),
                    )))
                }
                "resolve" => {
                    let val = args.into_iter().next().unwrap_or(JsValue::Undefined);
                    match val {
                        JsValue::Promise(_) => Ok(val),
                        other => Ok(JsValue::Promise(Box::new(PromiseState::Fulfilled(other)))),
                    }
                }
                "reject" => {
                    let reason = args.into_iter().next().unwrap_or(JsValue::Undefined);
                    Ok(JsValue::Promise(Box::new(PromiseState::Rejected(reason))))
                }
                _ => Err(EvalSignal::Fatal(format!(
                    "Promise.{method} is not supported"
                ))),
            },
            JsValue::Promise(state) => {
                let is_callable = |v: &JsValue| {
                    matches!(v, JsValue::Function(_) | JsValue::PromiseSettler { .. })
                };
                match method {
                    "then" => {
                        let on_fulfilled = args.first();
                        let on_rejected = args.get(1);
                        let (handler, payload) = match *state {
                            PromiseState::Fulfilled(v) => (on_fulfilled, Ok(v)),
                            PromiseState::Rejected(r) => (on_rejected, Err(r)),
                        };
                        match (handler, payload) {
                            (Some(cb), Ok(v)) if is_callable(cb) => {
                                match self.call_callable(cb, vec![v]) {
                                    Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                    Ok(res) => {
                                        Ok(JsValue::Promise(Box::new(PromiseState::Fulfilled(res))))
                                    }
                                    Err(EvalSignal::Throw(e)) => {
                                        Ok(JsValue::Promise(Box::new(PromiseState::Rejected(e))))
                                    }
                                    Err(sig) => Err(sig),
                                }
                            }
                            (Some(cb), Err(r)) if is_callable(cb) => {
                                match self.call_callable(cb, vec![r]) {
                                    Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                    Ok(res) => {
                                        Ok(JsValue::Promise(Box::new(PromiseState::Fulfilled(res))))
                                    }
                                    Err(EvalSignal::Throw(e)) => {
                                        Ok(JsValue::Promise(Box::new(PromiseState::Rejected(e))))
                                    }
                                    Err(sig) => Err(sig),
                                }
                            }
                            (_, Ok(v)) => {
                                Ok(JsValue::Promise(Box::new(PromiseState::Fulfilled(v))))
                            }
                            (_, Err(r)) => {
                                Ok(JsValue::Promise(Box::new(PromiseState::Rejected(r))))
                            }
                        }
                    }
                    "catch" => {
                        let on_rejected = args.first();
                        match *state {
                            PromiseState::Fulfilled(v) => {
                                Ok(JsValue::Promise(Box::new(PromiseState::Fulfilled(v))))
                            }
                            PromiseState::Rejected(r) => {
                                if let Some(cb) = on_rejected.filter(|v| is_callable(v)) {
                                    match self.call_callable(cb, vec![r]) {
                                        Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                        Ok(res) => Ok(JsValue::Promise(Box::new(
                                            PromiseState::Fulfilled(res),
                                        ))),
                                        Err(EvalSignal::Throw(e)) => Ok(JsValue::Promise(
                                            Box::new(PromiseState::Rejected(e)),
                                        )),
                                        Err(sig) => Err(sig),
                                    }
                                } else {
                                    Ok(JsValue::Promise(Box::new(PromiseState::Rejected(r))))
                                }
                            }
                        }
                    }
                    "finally" => {
                        if let Some(cb) = args.first().filter(|v| is_callable(v)) {
                            match self.call_callable(cb, Vec::new()) {
                                Ok(JsValue::Promise(p)) => {
                                    if let PromiseState::Rejected(e) = *p {
                                        return Ok(JsValue::Promise(Box::new(
                                            PromiseState::Rejected(e),
                                        )));
                                    }
                                }
                                Ok(_) => {}
                                Err(EvalSignal::Throw(e)) => {
                                    return Ok(JsValue::Promise(Box::new(PromiseState::Rejected(
                                        e,
                                    ))));
                                }
                                Err(sig) => return Err(sig),
                            }
                        }
                        Ok(JsValue::Promise(state))
                    }
                    other => Err(EvalSignal::Fatal(format!(
                        "TypeError: Promise.{other} is not a function"
                    ))),
                }
            }
            JsValue::HostObject("JSON") => match method {
                "parse" => {
                    let text = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                        EvalSignal::Throw(JsValue::String(format!("SyntaxError: {e}")))
                    })?;
                    Ok(JsValue::from_serde(&parsed))
                }
                "stringify" => {
                    let val = args.first().unwrap_or(&JsValue::Undefined);
                    let json_v = val
                        .to_serde()
                        .map_err(|e| EvalSignal::Throw(JsValue::String(e)))?;
                    let indent = args.get(2).map(|v| v.to_number() as usize).unwrap_or(0);
                    let mut writer = BoundedBytesWriter {
                        buf: Vec::new(),
                        limit: self.max_value_bytes(),
                    };
                    let write_res = if indent > 0 {
                        serde_json::to_writer_pretty(&mut writer, &json_v)
                    } else {
                        serde_json::to_writer(&mut writer, &json_v)
                    };
                    match write_res {
                        Ok(()) => {
                            let s = String::from_utf8(writer.buf).map_err(|e| {
                                EvalSignal::Fatal(format!("JSON.stringify UTF-8 error: {e}"))
                            })?;
                            Ok(JsValue::String(s))
                        }
                        Err(e) if e.is_io() => Err(self.range_error("JSON.stringify")),
                        Err(_) => Ok(JsValue::String(String::new())),
                    }
                }
                _ => Err(EvalSignal::Fatal(format!("JSON.{method} is not supported"))),
            },
            JsValue::HostObject("String") => match method {
                "raw" => self.eval_string_raw(args),
                _ => Err(EvalSignal::Fatal(format!(
                    "String.{method} is not supported"
                ))),
            },
            JsValue::HostObject("Object") => match method {
                "keys" => {
                    let keys = match args.first() {
                        Some(JsValue::Object(m)) => {
                            m.keys().cloned().map(JsValue::String).collect()
                        }
                        Some(JsValue::Array(a)) => (0..a.len())
                            .map(|i| JsValue::String(i.to_string()))
                            .collect(),
                        _ => Vec::new(),
                    };
                    Ok(JsValue::Array(keys))
                }
                "values" => {
                    let vals = match args.first() {
                        Some(JsValue::Object(m)) => m.values().cloned().collect(),
                        Some(JsValue::Array(a)) => a.clone(),
                        _ => Vec::new(),
                    };
                    Ok(JsValue::Array(vals))
                }
                "entries" => {
                    let entries = match args.first() {
                        Some(JsValue::Object(m)) => m
                            .iter()
                            .map(|(k, v)| {
                                JsValue::Array(vec![JsValue::String(k.clone()), v.clone()])
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    Ok(JsValue::Array(entries))
                }
                "fromEntries" => {
                    let mut out = BTreeMap::new();
                    let limit = self.max_value_bytes();
                    let mut total = 0usize;
                    if let Some(JsValue::Array(pairs)) = args.first() {
                        for pair in pairs {
                            self.tick()?;
                            if let JsValue::Array(kv) = pair {
                                if kv.len() >= 2 {
                                    let key =
                                        self.value_to_js_string(&kv[0], "Object.fromEntries")?;
                                    if !check_object_entry(&out, &key, &kv[1], &mut total, limit) {
                                        return Err(self.range_error("Object.fromEntries"));
                                    }
                                    out.insert(key, kv[1].clone());
                                }
                            }
                        }
                    }
                    Ok(JsValue::Object(out))
                }
                "assign" => {
                    let mut target = match args.first() {
                        Some(JsValue::Object(m)) => m.clone(),
                        _ => BTreeMap::new(),
                    };
                    let limit = self.max_value_bytes();
                    let mut total = if args.len() > 1 {
                        object_map_bytes(&target, None, limit)
                            .ok_or_else(|| self.range_error("Object.assign"))?
                    } else {
                        0
                    };
                    for src in args.iter().skip(1) {
                        if let JsValue::Object(m) = src {
                            for (k, v) in m {
                                self.tick()?;
                                if !check_object_entry(&target, k, v, &mut total, limit) {
                                    return Err(self.range_error("Object.assign"));
                                }
                                target.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    Ok(JsValue::Object(target))
                }
                _ => Err(EvalSignal::Fatal(format!(
                    "Object.{method} is not supported"
                ))),
            },
            JsValue::HostObject("Array") => match method {
                "isArray" => Ok(JsValue::Bool(matches!(
                    args.first(),
                    Some(JsValue::Array(_))
                ))),
                "from" => {
                    let map_fn = match args.get(1) {
                        None | Some(JsValue::Undefined) => None,
                        Some(v @ (JsValue::Function(_) | JsValue::PromiseSettler { .. })) => {
                            Some(v.clone())
                        }
                        Some(_) => {
                            return Err(EvalSignal::Throw(JsValue::String(
                                "TypeError: Array.from mapper is not a function".into(),
                            )))
                        }
                    };
                    let mut raw_items = match args.first() {
                        Some(JsValue::Set(set)) => {
                            let cap = set.len().min(PTC_MAX_STEPS.saturating_sub(self.steps));
                            let mut out = Vec::with_capacity(cap);
                            set.for_each_value(|v| {
                                self.tick()?;
                                out.push(v);
                                Ok(())
                            })?;
                            out
                        }
                        Some(JsValue::Array(a)) => {
                            self.charge_steps(a.len())?;
                            a.clone()
                        }
                        Some(JsValue::String(s)) => {
                            let mut out = Vec::new();
                            let mut total = 0usize;
                            for c in s.chars() {
                                self.tick()?;
                                let val = JsValue::String(c.to_string());
                                self.add_value_bytes(&val, &mut total, "Array.from")?;
                                out.push(val);
                            }
                            out
                        }
                        Some(JsValue::Object(map)) => {
                            let len = map.get("length").map(JsValue::to_number).unwrap_or(0.0);
                            let count = if len.is_finite() && len > 0.0 {
                                (len.trunc() as usize).min(PTC_MAX_STEPS)
                            } else {
                                0
                            };
                            let mut out = Vec::with_capacity(count.min(1024));
                            let mut total = 0usize;
                            for idx in 0..count {
                                self.tick()?;
                                let val = map
                                    .get(&idx.to_string())
                                    .cloned()
                                    .unwrap_or(JsValue::Undefined);
                                self.add_value_bytes(&val, &mut total, "Array.from")?;
                                out.push(val);
                            }
                            out
                        }
                        _ => Vec::new(),
                    };
                    if let Some(mapper) = map_fn {
                        let mut mapped = Vec::with_capacity(raw_items.len());
                        let mut total = 0usize;
                        for (idx, item) in raw_items.drain(..).enumerate() {
                            self.tick()?;
                            let val = self
                                .call_callable(&mapper, vec![item, JsValue::Number(idx as f64)])?;
                            self.add_value_bytes(&val, &mut total, "Array.from")?;
                            mapped.push(val);
                        }
                        raw_items = mapped;
                    }
                    Ok(JsValue::Array(raw_items))
                }
                _ => Err(EvalSignal::Fatal(format!(
                    "Array.{method} is not supported"
                ))),
            },
            JsValue::HostObject("Math") => {
                let nums: Vec<f64> = args.iter().map(JsValue::to_number).collect();
                let res = match method {
                    "min" | "max" if nums.iter().any(|n| n.is_nan()) => f64::NAN,
                    "min" => nums.into_iter().fold(f64::INFINITY, f64::min),
                    "max" => nums.into_iter().fold(f64::NEG_INFINITY, f64::max),
                    "floor" => nums.first().copied().unwrap_or(f64::NAN).floor(),
                    "ceil" => nums.first().copied().unwrap_or(f64::NAN).ceil(),
                    "round" => nums.first().copied().unwrap_or(f64::NAN).round(),
                    "abs" => nums.first().copied().unwrap_or(f64::NAN).abs(),
                    "trunc" => nums.first().copied().unwrap_or(f64::NAN).trunc(),
                    "sqrt" => nums.first().copied().unwrap_or(f64::NAN).sqrt(),
                    "pow" => nums
                        .first()
                        .copied()
                        .unwrap_or(f64::NAN)
                        .powf(nums.get(1).copied().unwrap_or(f64::NAN)),
                    _ => return Err(EvalSignal::Fatal(format!("Math.{method} is not supported"))),
                };
                Ok(JsValue::Number(res))
            }
            JsValue::Array(mut arr) => {
                let mut mutated = false;
                let result = match method {
                    "map" | "filter" => {
                        let Some(
                            callback @ (JsValue::Function(_)
                            | JsValue::HostObject("Number" | "String" | "Boolean")),
                        ) = args.first()
                        else {
                            return Err(EvalSignal::Fatal(format!(
                                "Array.{method} requires a callback"
                            )));
                        };
                        let mut out = if method == "map" {
                            let cap = arr.len().min(PTC_MAX_STEPS.saturating_sub(self.steps));
                            Vec::with_capacity(cap)
                        } else {
                            Vec::new()
                        };
                        let mut total = 0usize;
                        for (i, item) in arr.iter().enumerate() {
                            let value = match callback {
                                JsValue::Function(f) => self.call_user_fn(
                                    f,
                                    vec![item.clone(), JsValue::Number(i as f64)],
                                )?,
                                _ => {
                                    self.tick()?;
                                    match callback {
                                        JsValue::HostObject("Number") => {
                                            JsValue::Number(item.to_number())
                                        }
                                        JsValue::HostObject("String") => {
                                            let op = if method == "map" {
                                                "Array.map"
                                            } else {
                                                "Array.filter"
                                            };
                                            JsValue::String(self.value_to_js_string(item, op)?)
                                        }
                                        _ => JsValue::Bool(item.is_truthy()),
                                    }
                                }
                            };
                            if method == "map" {
                                self.add_value_bytes(&value, &mut total, "Array.map")?;
                                out.push(value);
                            } else if value.is_truthy() {
                                out.push(item.clone());
                            }
                        }
                        JsValue::Array(out)
                    }
                    "reduce" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.reduce requires a callback".into(),
                            ));
                        };
                        let (mut acc, start_idx) = if let Some(init) = args.get(1) {
                            (init.clone(), 0)
                        } else if !arr.is_empty() {
                            (arr[0].clone(), 1)
                        } else {
                            return Err(EvalSignal::Throw(JsValue::String(
                                "Reduce of empty array with no initial value".into(),
                            )));
                        };
                        for (i, item) in arr.iter().enumerate().skip(start_idx) {
                            acc = self.call_user_fn(
                                f,
                                vec![acc, item.clone(), JsValue::Number(i as f64)],
                            )?;
                        }
                        acc
                    }
                    "find" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal("Array.find requires a callback".into()));
                        };
                        let mut found = JsValue::Undefined;
                        for (i, item) in arr.iter().enumerate() {
                            if self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                                .is_truthy()
                            {
                                found = item.clone();
                                break;
                            }
                        }
                        found
                    }
                    "findIndex" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.findIndex requires a callback".into(),
                            ));
                        };
                        let mut idx = -1.0;
                        for (i, item) in arr.iter().enumerate() {
                            if self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                                .is_truthy()
                            {
                                idx = i as f64;
                                break;
                            }
                        }
                        JsValue::Number(idx)
                    }
                    "some" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal("Array.some requires a callback".into()));
                        };
                        let mut any = false;
                        for (i, item) in arr.iter().enumerate() {
                            if self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                                .is_truthy()
                            {
                                any = true;
                                break;
                            }
                        }
                        JsValue::Bool(any)
                    }
                    "every" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.every requires a callback".into(),
                            ));
                        };
                        let mut all = true;
                        for (i, item) in arr.iter().enumerate() {
                            if !self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                                .is_truthy()
                            {
                                all = false;
                                break;
                            }
                        }
                        JsValue::Bool(all)
                    }
                    "forEach" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.forEach requires a callback".into(),
                            ));
                        };
                        for (i, item) in arr.iter().enumerate() {
                            self.call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?;
                        }
                        JsValue::Undefined
                    }
                    "flat" => {
                        let mut total_len = 0usize;
                        for item in &arr {
                            let add = match item {
                                JsValue::Array(inner) => inner.len(),
                                _ => 1,
                            };
                            total_len = total_len
                                .checked_add(add)
                                .ok_or_else(|| self.range_error("Array.flat"))?;
                        }
                        let slot_bytes = total_len
                            .checked_mul(std::mem::size_of::<JsValue>())
                            .ok_or_else(|| self.range_error("Array.flat"))?;
                        self.check_byte_ceiling(slot_bytes, "Array.flat")?;
                        self.check_value_bytes_iter(
                            arr.iter().flat_map(|item| match item {
                                JsValue::Array(inner) => inner.as_slice(),
                                other => std::slice::from_ref(other),
                            }),
                            "Array.flat",
                        )?;
                        let cap = total_len.min(PTC_MAX_STEPS.saturating_sub(self.steps));
                        let mut out = Vec::with_capacity(cap);
                        for item in std::mem::take(&mut arr) {
                            match item {
                                JsValue::Array(inner) if inner.is_empty() => {
                                    self.tick()?;
                                }
                                JsValue::Array(inner) => {
                                    for elem in inner {
                                        self.tick()?;
                                        out.push(elem);
                                    }
                                }
                                other => {
                                    self.tick()?;
                                    out.push(other);
                                }
                            }
                        }
                        JsValue::Array(out)
                    }
                    "flatMap" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.flatMap requires a callback".into(),
                            ));
                        };
                        let mut out = Vec::new();
                        let mut total = 0usize;
                        for (i, item) in arr.iter().enumerate() {
                            match self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                            {
                                JsValue::Array(inner) => {
                                    for elem in inner {
                                        self.tick()?;
                                        self.add_value_bytes(&elem, &mut total, "Array.flatMap")?;
                                        out.push(elem);
                                    }
                                }
                                other => {
                                    self.add_value_bytes(&other, &mut total, "Array.flatMap")?;
                                    out.push(other);
                                }
                            }
                        }
                        JsValue::Array(out)
                    }
                    "slice" => {
                        let len = arr.len() as isize;
                        let start = normalize_slice_idx(
                            args.first().map(|v| v.to_number() as isize).unwrap_or(0),
                            len,
                        );
                        let end = normalize_slice_idx(
                            args.get(1).map(|v| v.to_number() as isize).unwrap_or(len),
                            len,
                        );
                        JsValue::Array(if start < end {
                            arr[start..end].to_vec()
                        } else {
                            Vec::new()
                        })
                    }
                    "concat" => {
                        let mut total_len = arr.len();
                        for arg in &args {
                            let add = match arg {
                                JsValue::Array(a) => a.len(),
                                _ => 1,
                            };
                            total_len = total_len
                                .checked_add(add)
                                .ok_or_else(|| self.range_error("Array.concat"))?;
                        }
                        let slot_bytes = total_len
                            .checked_mul(std::mem::size_of::<JsValue>())
                            .ok_or_else(|| self.range_error("Array.concat"))?;
                        self.check_byte_ceiling(slot_bytes, "Array.concat")?;
                        self.check_value_bytes_iter(
                            arr.iter().chain(args.iter().flat_map(|arg| match arg {
                                JsValue::Array(a) => a.as_slice(),
                                other => std::slice::from_ref(other),
                            })),
                            "Array.concat",
                        )?;
                        let cap = total_len.min(PTC_MAX_STEPS.saturating_sub(self.steps));
                        let mut out = Vec::with_capacity(cap);
                        for item in std::mem::take(&mut arr) {
                            self.tick()?;
                            out.push(item);
                        }
                        for arg in args {
                            match arg {
                                JsValue::Array(a) => {
                                    for item in a {
                                        self.tick()?;
                                        out.push(item);
                                    }
                                }
                                other => {
                                    self.tick()?;
                                    out.push(other);
                                }
                            }
                        }
                        JsValue::Array(out)
                    }
                    "join" => {
                        let sep = match args.first() {
                            Some(v) => self.value_to_js_string(v, "Array.join")?,
                            None => ",".into(),
                        };
                        let mut min_bytes = sep
                            .len()
                            .checked_mul(arr.len().saturating_sub(1))
                            .ok_or_else(|| self.range_error("Array.join"))?;
                        self.check_byte_ceiling(min_bytes, "Array.join")?;
                        for v in &arr {
                            self.tick()?;
                            if let JsValue::String(item) = v {
                                min_bytes = min_bytes
                                    .checked_add(item.len())
                                    .ok_or_else(|| self.range_error("Array.join"))?;
                                self.check_byte_ceiling(min_bytes, "Array.join")?;
                            }
                        }
                        let mut out = String::with_capacity(min_bytes);
                        for (i, v) in arr.iter().enumerate() {
                            if i > 0 {
                                self.push_bounded_str(&mut out, &sep, "Array.join")?;
                            }
                            if !matches!(v, JsValue::Null | JsValue::Undefined) {
                                self.append_js_string(v, &mut out, "Array.join")?;
                            }
                        }
                        JsValue::String(out)
                    }
                    "includes" => {
                        let target = args.first().unwrap_or(&JsValue::Undefined);
                        JsValue::Bool(arr.iter().any(|v| v.strict_eq(target)))
                    }
                    "indexOf" => {
                        let target = args.first().unwrap_or(&JsValue::Undefined);
                        let pos = arr
                            .iter()
                            .position(|v| v.strict_eq(target))
                            .map(|i| i as f64)
                            .unwrap_or(-1.0);
                        JsValue::Number(pos)
                    }
                    "push" => {
                        self.check_value_bytes_iter(arr.iter().chain(args.iter()), "Array.push")?;
                        arr.extend(args);
                        mutated = true;
                        JsValue::Number(arr.len() as f64)
                    }
                    "pop" => {
                        mutated = true;
                        arr.pop().unwrap_or(JsValue::Undefined)
                    }
                    "shift" => {
                        mutated = true;
                        if arr.is_empty() {
                            JsValue::Undefined
                        } else {
                            arr.remove(0)
                        }
                    }
                    "reverse" => {
                        arr.reverse();
                        mutated = true;
                        JsValue::Array(arr.clone())
                    }
                    "sort" => {
                        if let Some(JsValue::Function(f)) = args.first() {
                            // Simple insertion sort to propagate EvalResult errors cleanly.
                            for i in 1..arr.len() {
                                self.tick()?;
                                let mut j = i;
                                while j > 0 {
                                    let cmp = self
                                        .call_user_fn(f, vec![arr[j - 1].clone(), arr[j].clone()])?
                                        .to_number();
                                    if cmp > 0.0 {
                                        arr.swap(j - 1, j);
                                        j -= 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                        } else {
                            let cap = arr.len().min(PTC_MAX_STEPS.saturating_sub(self.steps));
                            let mut keyed = Vec::with_capacity(cap);
                            for item in arr {
                                self.tick()?;
                                let key = self.value_to_js_string(&item, "Array.sort")?;
                                keyed.push((key, item));
                            }
                            keyed.sort_by(|a, b| a.0.cmp(&b.0));
                            arr = keyed.into_iter().map(|(_, item)| item).collect();
                        }
                        mutated = true;
                        JsValue::Array(arr.clone())
                    }
                    other => {
                        return Err(EvalSignal::Fatal(format!(
                            "TypeError: array.{other} is not a function"
                        )))
                    }
                };
                if mutated {
                    if let Some(loc) = location {
                        self.write_location(&loc, JsValue::Array(arr))?;
                    }
                }
                Ok(result)
            }
            JsValue::String(s) => match method {
                "charCodeAt" => {
                    let index = args.first().map_or(0.0, JsValue::to_number).trunc();
                    let code = if index < 0.0 || index >= s.len() as f64 {
                        f64::NAN
                    } else {
                        s.encode_utf16()
                            .nth(index as usize)
                            .map_or(f64::NAN, f64::from)
                    };
                    Ok(JsValue::Number(code))
                }
                "trim" => Ok(JsValue::String(s.trim().to_owned())),
                "trimStart" => Ok(JsValue::String(s.trim_start().to_owned())),
                "trimEnd" => Ok(JsValue::String(s.trim_end().to_owned())),
                "toLowerCase" => Ok(JsValue::String(s.to_lowercase())),
                "toUpperCase" => Ok(JsValue::String(s.to_uppercase())),
                "includes" => {
                    let needle = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    Ok(JsValue::Bool(s.contains(&needle)))
                }
                "startsWith" => {
                    let needle = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    Ok(JsValue::Bool(s.starts_with(&needle)))
                }
                "endsWith" => {
                    let needle = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    Ok(JsValue::Bool(s.ends_with(&needle)))
                }
                "indexOf" => {
                    let needle = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let from_char = args
                        .get(1)
                        .map(|v| {
                            let n = v.to_number();
                            if n.is_nan() || n <= 0.0 {
                                0usize
                            } else {
                                n.trunc() as usize
                            }
                        })
                        .unwrap_or(0);
                    let pos = if from_char == 0 {
                        s.find(&needle)
                            .map(|b| s[..b].chars().count() as f64)
                            .unwrap_or(-1.0)
                    } else {
                        let start_byte = s
                            .char_indices()
                            .nth(from_char)
                            .map(|(b, _)| b)
                            .unwrap_or(s.len());
                        s[start_byte..]
                            .find(&needle)
                            .map(|rel| {
                                (from_char + s[start_byte..start_byte + rel].chars().count()) as f64
                            })
                            .unwrap_or(-1.0)
                    };
                    Ok(JsValue::Number(pos))
                }
                "lastIndexOf" => {
                    let needle = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let char_len = s.chars().count();
                    let max_pos = match args.get(1) {
                        None | Some(JsValue::Undefined) => char_len,
                        Some(v) => {
                            let n = v.to_number();
                            if n.is_nan() {
                                char_len
                            } else if n <= 0.0 {
                                0
                            } else {
                                (n.trunc() as usize).min(char_len)
                            }
                        }
                    };
                    if needle.is_empty() {
                        return Ok(JsValue::Number(max_pos as f64));
                    }
                    let needle_chars = needle.chars().count();
                    let search_end_char = max_pos.saturating_add(needle_chars).min(char_len);
                    let search_end_byte = s
                        .char_indices()
                        .nth(search_end_char)
                        .map(|(b, _)| b)
                        .unwrap_or(s.len());
                    let pos = s[..search_end_byte]
                        .rfind(&needle)
                        .map(|b| s[..b].chars().count() as f64)
                        .unwrap_or(-1.0);
                    Ok(JsValue::Number(pos))
                }
                "padStart" | "padEnd" => {
                    let op = if method == "padStart" {
                        "String.padStart"
                    } else {
                        "String.padEnd"
                    };
                    let target_len = args
                        .first()
                        .map(|v| {
                            let n = v.to_number();
                            if n.is_nan() || n <= 0.0 {
                                0usize
                            } else {
                                n.trunc().min(usize::MAX as f64) as usize
                            }
                        })
                        .unwrap_or(0);
                    let current_chars = s.chars().count();
                    if target_len <= current_chars {
                        return Ok(JsValue::String(s));
                    }
                    let pad_str = match args.get(1) {
                        None | Some(JsValue::Undefined) => " ".to_owned(),
                        Some(v) => self.value_to_js_string(v, op)?,
                    };
                    let pad_chars: Vec<char> = pad_str.chars().collect();
                    if pad_chars.is_empty() {
                        return Ok(JsValue::String(s));
                    }
                    let needed = target_len - current_chars;
                    // Conservative upper bound on UTF-8 bytes before allocating.
                    let est_pad_bytes = needed
                        .checked_mul(4)
                        .and_then(|b| b.checked_add(s.len()))
                        .ok_or_else(|| self.range_error(op))?;
                    if est_pad_bytes > self.max_value_bytes() {
                        // Compute exact byte count before rejecting so valid ASCII
                        // padding within the byte ceiling succeeds.
                        let full_reps = needed / pad_chars.len();
                        let rem_chars = needed % pad_chars.len();
                        let rem_bytes: usize =
                            pad_chars[..rem_chars].iter().map(|c| c.len_utf8()).sum();
                        let exact_bytes = full_reps
                            .checked_mul(pad_str.len())
                            .and_then(|b| b.checked_add(rem_bytes))
                            .and_then(|b| b.checked_add(s.len()))
                            .ok_or_else(|| self.range_error(op))?;
                        self.check_byte_ceiling(exact_bytes, op)?;
                    }
                    let mut padding = String::new();
                    let full_reps = needed / pad_chars.len();
                    let rem_chars = needed % pad_chars.len();
                    for _ in 0..full_reps {
                        padding.push_str(&pad_str);
                    }
                    for &ch in &pad_chars[..rem_chars] {
                        padding.push(ch);
                    }
                    let total_bytes = s
                        .len()
                        .checked_add(padding.len())
                        .ok_or_else(|| self.range_error(op))?;
                    self.check_byte_ceiling(total_bytes, op)?;
                    let mut out = String::with_capacity(total_bytes);
                    if method == "padStart" {
                        out.push_str(&padding);
                        out.push_str(&s);
                    } else {
                        out.push_str(&s);
                        out.push_str(&padding);
                    }
                    Ok(JsValue::String(out))
                }
                "charAt" => {
                    let raw = args.first().map_or(0.0, JsValue::to_number);
                    let idx = if raw.is_nan() { 0.0 } else { raw.trunc() };
                    if idx < 0.0 {
                        return Ok(JsValue::String(String::new()));
                    }
                    let out = s
                        .chars()
                        .nth(idx as usize)
                        .map(|c| c.to_string())
                        .unwrap_or_default();
                    Ok(JsValue::String(out))
                }
                "at" => {
                    let raw = args.first().map_or(0.0, JsValue::to_number);
                    let idx = if raw.is_nan() {
                        0isize
                    } else {
                        raw.trunc() as isize
                    };
                    let chars: Vec<char> = s.chars().collect();
                    let len = chars.len() as isize;
                    let resolved = if idx < 0 { len + idx } else { idx };
                    if resolved < 0 || resolved >= len {
                        Ok(JsValue::Undefined)
                    } else {
                        Ok(JsValue::String(chars[resolved as usize].to_string()))
                    }
                }
                "localeCompare" => {
                    let other = args
                        .first()
                        .map(|v| self.value_to_js_string(v, "String.localeCompare"))
                        .transpose()?
                        .unwrap_or_default();
                    let ord = match s.cmp(&other) {
                        std::cmp::Ordering::Less => -1.0,
                        std::cmp::Ordering::Equal => 0.0,
                        std::cmp::Ordering::Greater => 1.0,
                    };
                    Ok(JsValue::Number(ord))
                }
                "search" => {
                    let (pat, flags) = match args.first() {
                        Some(JsValue::Object(re_obj)) if re_obj.contains_key("__regex_pattern") => {
                            let pat = match re_obj.get("__regex_pattern") {
                                Some(v) => self.value_to_js_string(v, "String.search")?,
                                None => String::new(),
                            };
                            let flags = match re_obj.get("__regex_flags") {
                                Some(v) => self.value_to_js_string(v, "String.search")?,
                                None => String::new(),
                            };
                            (pat, flags)
                        }
                        None | Some(JsValue::Undefined) => (String::new(), String::new()),
                        Some(v) => (self.value_to_js_string(v, "String.search")?, String::new()),
                    };
                    let re = self.compile_regex(&pat, &flags)?;
                    let pos = re
                        .find(&s)
                        .map(|m| s[..m.start()].chars().count() as f64)
                        .unwrap_or(-1.0);
                    Ok(JsValue::Number(pos))
                }
                "split" => {
                    let limit = match args.get(1) {
                        None | Some(JsValue::Undefined) => None,
                        Some(v) => {
                            let n = v.to_number();
                            if !n.is_finite() || n <= 0.0 {
                                Some(0usize)
                            } else {
                                Some(n.trunc().min(usize::MAX as f64) as usize)
                            }
                        }
                    };
                    if limit == Some(0) {
                        return Ok(JsValue::Array(Vec::new()));
                    }
                    if let Some(JsValue::Object(re_obj)) = args.first() {
                        if let Some(JsValue::String(pat)) = re_obj.get("__regex_pattern") {
                            let flags = match re_obj.get("__regex_flags") {
                                Some(v) => self.value_to_js_string(v, "String.split")?,
                                None => String::new(),
                            };
                            let re = self.compile_regex(pat, &flags)?;
                            let mut out = Vec::new();
                            let mut last = 0usize;
                            let has_groups = re.captures_len() > 1;
                            if has_groups {
                                for caps in re.captures_iter(&s) {
                                    self.tick()?;
                                    let Some(m) = caps.get(0) else {
                                        break;
                                    };
                                    out.push(JsValue::String(s[last..m.start()].to_owned()));
                                    if limit.is_some_and(|l| out.len() >= l) {
                                        return Ok(JsValue::Array(out));
                                    }
                                    for group in caps.iter().skip(1) {
                                        out.push(match group {
                                            Some(g) => JsValue::String(g.as_str().to_owned()),
                                            None => JsValue::Undefined,
                                        });
                                        if limit.is_some_and(|l| out.len() >= l) {
                                            return Ok(JsValue::Array(out));
                                        }
                                    }
                                    last = m.end();
                                }
                                out.push(JsValue::String(s[last..].to_owned()));
                            } else {
                                for part in re.split(&s) {
                                    self.tick()?;
                                    out.push(JsValue::String(part.to_owned()));
                                    if limit.is_some_and(|l| out.len() >= l) {
                                        break;
                                    }
                                }
                            }
                            return Ok(JsValue::Array(out));
                        }
                    }
                    let sep = match args.first() {
                        None | Some(JsValue::Undefined) => None,
                        Some(v) => Some(self.value_to_js_string(v, "String.split")?),
                    };
                    let parts: Vec<JsValue> = match sep.as_deref() {
                        None => vec![JsValue::String(s)],
                        Some("") => {
                            let mut out = Vec::new();
                            for c in s.chars() {
                                self.tick()?;
                                out.push(JsValue::String(c.to_string()));
                                if limit.is_some_and(|l| out.len() >= l) {
                                    break;
                                }
                            }
                            out
                        }
                        Some(d) => {
                            let mut out = Vec::new();
                            for p in s.split(d) {
                                self.tick()?;
                                out.push(JsValue::String(p.to_owned()));
                                if limit.is_some_and(|l| out.len() >= l) {
                                    break;
                                }
                            }
                            out
                        }
                    };
                    Ok(JsValue::Array(parts))
                }
                "slice" => {
                    let chars: Vec<char> = s.chars().collect();
                    let len = chars.len() as isize;
                    let start = normalize_slice_idx(
                        args.first().map(|v| v.to_number() as isize).unwrap_or(0),
                        len,
                    );
                    let end = normalize_slice_idx(
                        args.get(1).map(|v| v.to_number() as isize).unwrap_or(len),
                        len,
                    );
                    let sliced: String = if start < end {
                        chars[start..end].iter().collect()
                    } else {
                        String::new()
                    };
                    Ok(JsValue::String(sliced))
                }
                "substring" => {
                    let chars: Vec<char> = s.chars().collect();
                    let len = chars.len();
                    let clamp_sub = |arg: Option<&JsValue>, default: usize| -> usize {
                        match arg {
                            None | Some(JsValue::Undefined) => default,
                            Some(v) => {
                                let n = v.to_number();
                                if n.is_nan() || n <= 0.0 {
                                    0
                                } else if n >= len as f64 {
                                    len
                                } else {
                                    n.trunc() as usize
                                }
                            }
                        }
                    };
                    let mut start = clamp_sub(args.first(), 0);
                    let mut end = clamp_sub(args.get(1), len);
                    if start > end {
                        std::mem::swap(&mut start, &mut end);
                    }
                    let sliced: String = chars[start..end].iter().collect();
                    Ok(JsValue::String(sliced))
                }
                "replace" | "replaceAll" => {
                    let op = if method == "replaceAll" {
                        "String.replaceAll"
                    } else {
                        "String.replace"
                    };
                    let repl_fn = match args.get(1) {
                        Some(v @ (JsValue::Function(_) | JsValue::PromiseSettler { .. })) => {
                            Some(v.clone())
                        }
                        _ => None,
                    };
                    if let Some(callback) = repl_fn {
                        if let Some(JsValue::Object(re_obj)) = args.first() {
                            if let Some(JsValue::String(pat)) = re_obj.get("__regex_pattern") {
                                let flags = match re_obj.get("__regex_flags") {
                                    Some(v) => self.value_to_js_string(v, op)?,
                                    None => String::new(),
                                };
                                let re = self.compile_regex(pat, &flags)?;
                                let is_all = method == "replaceAll" || flags.contains('g');
                                let mut out = String::new();
                                let mut last = 0usize;
                                for caps in re.captures_iter(&s) {
                                    self.tick()?;
                                    let Some(m) = caps.get(0) else {
                                        break;
                                    };
                                    self.push_bounded_str(&mut out, &s[last..m.start()], op)?;
                                    let mut cb_args = Vec::with_capacity(caps.len() + 2);
                                    cb_args.push(JsValue::String(m.as_str().to_owned()));
                                    for group in caps.iter().skip(1) {
                                        cb_args.push(match group {
                                            Some(g) => JsValue::String(g.as_str().to_owned()),
                                            None => JsValue::Undefined,
                                        });
                                    }
                                    cb_args.push(JsValue::Number(
                                        s[..m.start()].chars().count() as f64
                                    ));
                                    cb_args.push(JsValue::String(s.clone()));
                                    let replaced_val = self.call_callable(&callback, cb_args)?;
                                    let replaced = self.value_to_js_string(&replaced_val, op)?;
                                    self.push_bounded_str(&mut out, &replaced, op)?;
                                    last = m.end();
                                    if !is_all {
                                        break;
                                    }
                                }
                                self.push_bounded_str(&mut out, &s[last..], op)?;
                                return Ok(JsValue::String(out));
                            }
                        }
                        let needle = match args.first() {
                            Some(v) => self.value_to_js_string(v, op)?,
                            None => String::new(),
                        };
                        let mut out = String::new();
                        if needle.is_empty() {
                            if method == "replaceAll" {
                                for (char_idx, (byte_idx, ch)) in s.char_indices().enumerate() {
                                    self.tick()?;
                                    let replaced_val = self.call_callable(
                                        &callback,
                                        vec![
                                            JsValue::String(String::new()),
                                            JsValue::Number(char_idx as f64),
                                            JsValue::String(s.clone()),
                                        ],
                                    )?;
                                    let replaced = self.value_to_js_string(&replaced_val, op)?;
                                    self.push_bounded_str(&mut out, &replaced, op)?;
                                    let next_byte = byte_idx + ch.len_utf8();
                                    self.push_bounded_str(&mut out, &s[byte_idx..next_byte], op)?;
                                }
                                let tail_val = self.call_callable(
                                    &callback,
                                    vec![
                                        JsValue::String(String::new()),
                                        JsValue::Number(s.chars().count() as f64),
                                        JsValue::String(s.clone()),
                                    ],
                                )?;
                                let tail = self.value_to_js_string(&tail_val, op)?;
                                self.push_bounded_str(&mut out, &tail, op)?;
                            } else {
                                let replaced_val = self.call_callable(
                                    &callback,
                                    vec![
                                        JsValue::String(String::new()),
                                        JsValue::Number(0.0),
                                        JsValue::String(s.clone()),
                                    ],
                                )?;
                                let replaced = self.value_to_js_string(&replaced_val, op)?;
                                self.push_bounded_str(&mut out, &replaced, op)?;
                                self.push_bounded_str(&mut out, &s, op)?;
                            }
                            return Ok(JsValue::String(out));
                        }
                        let mut last = 0usize;
                        for (idx, matched) in s.match_indices(&needle) {
                            self.tick()?;
                            self.push_bounded_str(&mut out, &s[last..idx], op)?;
                            let replaced_val = self.call_callable(
                                &callback,
                                vec![
                                    JsValue::String(matched.to_owned()),
                                    JsValue::Number(s[..idx].chars().count() as f64),
                                    JsValue::String(s.clone()),
                                ],
                            )?;
                            let replaced = self.value_to_js_string(&replaced_val, op)?;
                            self.push_bounded_str(&mut out, &replaced, op)?;
                            last = idx + matched.len();
                            if method != "replaceAll" {
                                break;
                            }
                        }
                        self.push_bounded_str(&mut out, &s[last..], op)?;
                        return Ok(JsValue::String(out));
                    }
                    let repl = match args.get(1) {
                        Some(v) => self.value_to_js_string(v, op)?,
                        None => String::new(),
                    };
                    if let Some(JsValue::Object(re_obj)) = args.first() {
                        if let Some(JsValue::String(pat)) = re_obj.get("__regex_pattern") {
                            let flags = match re_obj.get("__regex_flags") {
                                Some(v) => self.value_to_js_string(v, op)?,
                                None => String::new(),
                            };
                            let re = self.compile_regex(pat, &flags)?;
                            let is_all = method == "replaceAll" || flags.contains('g');
                            if !repl.contains('$') {
                                if !is_all {
                                    let Some(m) = re.find(&s) else {
                                        return Ok(JsValue::String(s));
                                    };
                                    let out_len = (s.len() - (m.end() - m.start()))
                                        .checked_add(repl.len())
                                        .ok_or_else(|| self.range_error(op))?;
                                    self.check_byte_ceiling(out_len, op)?;
                                    let mut out = String::with_capacity(out_len);
                                    out.push_str(&s[..m.start()]);
                                    out.push_str(&repl);
                                    out.push_str(&s[m.end()..]);
                                    return Ok(JsValue::String(out));
                                }
                                if repl.is_empty() {
                                    return Ok(JsValue::String(
                                        re.replace_all(&s, "").into_owned(),
                                    ));
                                }
                                let mut out_len = s.len();
                                for m in re.find_iter(&s) {
                                    let mlen = m.end() - m.start();
                                    if repl.len() >= mlen {
                                        out_len = out_len
                                            .checked_add(repl.len() - mlen)
                                            .ok_or_else(|| self.range_error(op))?;
                                        self.check_byte_ceiling(out_len, op)?;
                                    } else {
                                        out_len -= mlen - repl.len();
                                    }
                                }
                                let mut out = String::with_capacity(out_len);
                                let mut last = 0usize;
                                for m in re.find_iter(&s) {
                                    out.push_str(&s[last..m.start()]);
                                    out.push_str(&repl);
                                    last = m.end();
                                }
                                out.push_str(&s[last..]);
                                return Ok(JsValue::String(out));
                            }
                            let mut out = String::new();
                            let mut last = 0usize;
                            for caps in re.captures_iter(&s) {
                                let Some(m) = caps.get(0) else {
                                    break;
                                };
                                self.push_bounded_str(&mut out, &s[last..m.start()], op)?;
                                self.expand_regex_replacement_bounded(&caps, &repl, &mut out, op)?;
                                last = m.end();
                                if !is_all {
                                    break;
                                }
                            }
                            self.push_bounded_str(&mut out, &s[last..], op)?;
                            return Ok(JsValue::String(out));
                        }
                    }
                    let needle = match args.first() {
                        Some(v) => self.value_to_js_string(v, op)?,
                        None => String::new(),
                    };
                    let out = if method == "replaceAll" {
                        if repl.len() <= needle.len() {
                            s.replace(&needle, &repl)
                        } else {
                            let delta = repl.len() - needle.len();
                            let mut out_len = s.len();
                            for _ in s.match_indices(&needle) {
                                out_len = out_len
                                    .checked_add(delta)
                                    .ok_or_else(|| self.range_error(op))?;
                                self.check_byte_ceiling(out_len, op)?;
                            }
                            let mut out = String::with_capacity(out_len);
                            let mut last = 0usize;
                            for (idx, matched) in s.match_indices(&needle) {
                                out.push_str(&s[last..idx]);
                                out.push_str(&repl);
                                last = idx + matched.len();
                            }
                            out.push_str(&s[last..]);
                            out
                        }
                    } else {
                        let Some(idx) = s.find(&needle) else {
                            return Ok(JsValue::String(s));
                        };
                        let out_len = (s.len() - needle.len())
                            .checked_add(repl.len())
                            .ok_or_else(|| self.range_error(op))?;
                        self.check_byte_ceiling(out_len, op)?;
                        let mut out = String::with_capacity(out_len);
                        out.push_str(&s[..idx]);
                        out.push_str(&repl);
                        out.push_str(&s[idx + needle.len()..]);
                        out
                    };
                    Ok(JsValue::String(out))
                }
                "match" => {
                    if let Some(JsValue::Object(re_obj)) = args.first() {
                        if let Some(JsValue::String(pat)) = re_obj.get("__regex_pattern") {
                            let flags = match re_obj.get("__regex_flags") {
                                Some(v) => self.value_to_js_string(v, "String.match")?,
                                None => String::new(),
                            };
                            let re = self.compile_regex(pat, &flags)?;
                            if flags.contains('g') {
                                let mut matches = Vec::new();
                                for m in re.find_iter(&s) {
                                    self.tick()?;
                                    matches.push(JsValue::String(m.as_str().to_owned()));
                                }
                                return Ok(if matches.is_empty() {
                                    JsValue::Null
                                } else {
                                    JsValue::Array(matches)
                                });
                            }
                            if let Some(caps) = re.captures(&s) {
                                let groups: Vec<JsValue> = caps
                                    .iter()
                                    .map(|m| {
                                        m.map(|v| JsValue::String(v.as_str().to_owned()))
                                            .unwrap_or(JsValue::Undefined)
                                    })
                                    .collect();
                                return Ok(JsValue::Array(groups));
                            }
                            return Ok(JsValue::Null);
                        }
                    }
                    Ok(JsValue::Null)
                }
                "repeat" => {
                    let count = args
                        .first()
                        .map(|v| v.to_number().max(0.0) as usize)
                        .unwrap_or(0);
                    if s.is_empty() || count == 0 {
                        return Ok(JsValue::String(String::new()));
                    }
                    let total = s
                        .len()
                        .checked_mul(count)
                        .ok_or_else(|| self.range_error("String.repeat"))?;
                    self.check_byte_ceiling(total, "String.repeat")?;
                    Ok(JsValue::String(s.repeat(count)))
                }
                other => Err(EvalSignal::Fatal(format!(
                    "TypeError: string.{other} is not a function"
                ))),
            },
            JsValue::Object(ref obj) if obj.contains_key("__regex_pattern") && method == "test" => {
                let pat = match obj.get("__regex_pattern") {
                    Some(v) => self.value_to_js_string(v, "RegExp.test")?,
                    None => String::new(),
                };
                let flags = match obj.get("__regex_flags") {
                    Some(v) => self.value_to_js_string(v, "RegExp.test")?,
                    None => String::new(),
                };
                let target = match args.first() {
                    Some(v) => self.value_to_js_string(v, "RegExp.test")?,
                    None => String::new(),
                };
                let re = self.compile_regex(&pat, &flags)?;
                Ok(JsValue::Bool(re.is_match(&target)))
            }
            _ => Err(EvalSignal::Fatal(format!(
                "TypeError: cannot call method '{method}' on value"
            ))),
        }
    }

    fn eval_tools_method(&mut self, method: &str, args: Vec<JsValue>) -> EvalResult<JsValue> {
        match method {
            "then" => Err(EvalSignal::Fatal(
                "TypeError: tools.then is not a function".into(),
            )),
            "verifyPaper" => self.verify_paper(&args),
            "invoke" => {
                let name = args.first().map(JsValue::to_js_string).unwrap_or_default();
                if name.is_empty() {
                    return Err(EvalSignal::Fatal(
                        "tools.invoke requires a tool name".into(),
                    ));
                }
                let payload = args
                    .get(1)
                    .map(JsValue::to_serde)
                    .transpose()
                    .map_err(EvalSignal::Fatal)?
                    .unwrap_or_else(|| json!({}));
                Ok(JsValue::PendingCall {
                    name,
                    args: payload,
                    mode: PendingMode::Invoke,
                })
            }
            "call" => {
                let name = args.first().map(JsValue::to_js_string).unwrap_or_default();
                if name.is_empty() {
                    return Err(EvalSignal::Fatal("tools.call requires a tool name".into()));
                }
                let payload = args
                    .get(1)
                    .map(JsValue::to_serde)
                    .transpose()
                    .map_err(EvalSignal::Fatal)?
                    .unwrap_or_else(|| json!({}));
                Ok(JsValue::PendingCall {
                    name,
                    args: payload,
                    mode: PendingMode::Call,
                })
            }
            "value" => {
                self.result_reads += 1;
                let Some(JsValue::Object(receipt)) = args.first() else {
                    return Err(EvalSignal::Fatal(
                        "tools.value requires a receipt returned by tools.call".into(),
                    ));
                };
                if receipt.get("status").map(JsValue::to_js_string).as_deref() != Some("ok") {
                    let out = receipt
                        .get("output")
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| "tool call failed".into());
                    return Err(EvalSignal::Fatal(format!(
                        "tools.value on failed receipt: {out}"
                    )));
                }
                let out = receipt
                    .get("output")
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                Ok(decode_tool_output_to_js(&out))
            }
            "parallel" | "callMany" => {
                let Some(JsValue::Array(entries)) = args.first() else {
                    return Err(EvalSignal::Fatal(format!(
                        "tools.{method} requires an array of calls"
                    )));
                };
                let execution = if method == "parallel" {
                    "parallel".to_owned()
                } else {
                    args.get(1)
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| "auto".into())
                };
                let mut pending = Vec::with_capacity(entries.len());
                for entry in entries {
                    let JsValue::Object(map) = entry else {
                        return Err(EvalSignal::Fatal(
                            "each call entry must be an object {name, arguments}".into(),
                        ));
                    };
                    let name = map
                        .get("name")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    let call_args = map
                        .get("arguments")
                        .map(JsValue::to_serde)
                        .transpose()
                        .map_err(EvalSignal::Fatal)?
                        .unwrap_or_else(|| json!({}));
                    pending.push(JsValue::PendingCall {
                        name,
                        args: call_args,
                        mode: PendingMode::Call,
                    });
                }
                if execution == "sequential" {
                    let mut out = Vec::with_capacity(pending.len());
                    for p in pending {
                        out.push(self.resolve_pending(p)?);
                    }
                    Ok(JsValue::Array(out))
                } else {
                    self.resolve_promise_all(pending)
                }
            }
            "parseJSON" => {
                let text = args.first().map(JsValue::to_js_string).unwrap_or_default();
                let parsed = parse_exact_json(&text)
                    .map_err(|e| EvalSignal::Throw(JsValue::String(format!("SyntaxError: {e}"))))?;
                Ok(JsValue::from_exact_json_owned(parsed))
            }
            "keep" | "inputs" | "result" | "plan" | "reconcile" | "status" => {
                if method == "keep" && self.kept.len() >= PTC_MAX_CHILD_CALLS {
                    return Err(EvalSignal::Fatal("tools.keep limit exceeded".into()));
                }
                if method == "result" {
                    self.retained_reads += 1;
                    if self.retained_reads > PTC_MAX_CHILD_CALLS {
                        return Err(EvalSignal::Fatal(
                            "retained_result_unavailable: read limit".into(),
                        ));
                    }
                } else if method != "keep" {
                    self.directory_queries += 1;
                    if self.directory_queries > PTC_MAX_CATALOG_SEARCHES {
                        return Err(EvalSignal::Fatal("workflow query limit exceeded".into()));
                    }
                }
                let params = args
                    .iter()
                    .map(JsValue::to_serde)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(EvalSignal::Fatal)?;
                let keep_input_bytes = if method == "keep" {
                    let remaining = PTC_MAX_RESULT_BYTES.saturating_sub(self.kept_bytes);
                    let mut sum = 0usize;
                    for param in &params {
                        let Some(len) = json_serialized_len_bounded(param, remaining - sum) else {
                            return Err(EvalSignal::Fatal(format!(
                                "tools.keep exceeds {PTC_MAX_RESULT_BYTES} byte limit"
                            )));
                        };
                        sum += len;
                    }
                    sum
                } else {
                    0
                };
                let response = self
                    .host
                    .workflow(method, &params)
                    .map_err(EvalSignal::Fatal)?;
                if method == "result" {
                    let remaining = PTC_MAX_RESULT_BYTES.saturating_sub(self.retained_bytes);
                    let response_bytes = match &response {
                        PtcLocalResult::Original(s) => (s.len() <= remaining).then_some(s.len()),
                        PtcLocalResult::Json(v) => json_serialized_len_bounded(v, remaining),
                    };
                    let Some(bytes) = response_bytes else {
                        return Err(EvalSignal::Fatal(
                            "retained_result_unavailable: byte limit".into(),
                        ));
                    };
                    self.retained_bytes += bytes;
                    self.result_reads += 1;
                }
                match response {
                    PtcLocalResult::Original(s) => Ok(decode_tool_output_to_js(&s)),
                    PtcLocalResult::Json(v) => {
                        if method == "keep" {
                            let remaining = PTC_MAX_RESULT_BYTES.saturating_sub(self.kept_bytes);
                            let Some(output_bytes) = json_serialized_len_bounded(&v, remaining)
                            else {
                                return Err(EvalSignal::Fatal(format!(
                                    "tools.keep exceeds {PTC_MAX_RESULT_BYTES} byte limit"
                                )));
                            };
                            self.kept_bytes += keep_input_bytes.max(output_bytes);
                            self.kept.push(v.clone());
                        }
                        Ok(JsValue::from_serde(&v))
                    }
                }
            }
            "observe" => {
                let reason = match args.first() {
                    Some(v) => Some(self.value_to_js_string(v, "tools.observe")?),
                    None => None,
                }
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "model_judgment_required".into());
                let data = args
                    .get(1)
                    .map(JsValue::to_serde)
                    .transpose()
                    .map_err(EvalSignal::Fatal)?
                    .unwrap_or(Value::Null);
                Err(EvalSignal::Observe { reason, data })
            }
            // Direct ergonomic proxy: `await tools.<EXACT_NAME>(args)`
            exact_name => {
                let payload = args
                    .first()
                    .map(JsValue::to_serde)
                    .transpose()
                    .map_err(EvalSignal::Fatal)?
                    .unwrap_or_else(|| json!({}));
                Ok(JsValue::PendingCall {
                    name: exact_name.to_owned(),
                    args: payload,
                    mode: PendingMode::Invoke,
                })
            }
        }
    }
}

fn source_signal(flag: impl Fn(&str) -> bool) -> Option<&'static str> {
    if flag("truncated") {
        Some("truncated")
    } else if flag("partial") {
        Some("partial")
    } else if flag("has_more") || flag("hasMore") {
        Some("more")
    } else {
        None
    }
}

fn raw_source_signal(output: &str) -> Option<&'static str> {
    let text = output.trim_start();
    if !text.starts_with('{') {
        return None;
    }
    // Deserialization skips row bodies and unrelated values. Inspect only the
    // actual top-level booleans, never substrings in user or provider text.
    #[derive(serde::Deserialize)]
    struct Flags {
        #[serde(default)]
        truncated: Value,
        #[serde(default)]
        partial: Value,
        #[serde(default)]
        has_more: Value,
        #[serde(default, rename = "hasMore")]
        camel_more: Value,
    }
    let flags: Flags = serde_json::from_str(text).ok()?;
    source_signal(|name| match name {
        "truncated" => flags.truncated == true,
        "partial" => flags.partial == true,
        "has_more" => flags.has_more == true,
        "hasMore" => flags.camel_more == true,
        _ => false,
    })
}

fn decode_tool_output_with_signal(output: &str) -> (JsValue, Option<&'static str>) {
    let trimmed = output.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(exact) = parse_exact_json(trimmed) {
            let signal = match &exact {
                ExactJson::Object(entries) => source_signal(|name| {
                    entries
                        .iter()
                        .any(|(k, v)| k == name && matches!(v, ExactJson::Bool(true)))
                }),
                _ => None,
            };
            return (JsValue::from_exact_json_owned(exact), signal);
        }
    }
    (JsValue::String(output.to_owned()), None)
}

fn decode_tool_output_to_js(output: &str) -> JsValue {
    decode_tool_output_with_signal(output).0
}

fn cmp_values(l: &JsValue, r: &JsValue, pred: impl FnOnce(std::cmp::Ordering) -> bool) -> bool {
    match (l, r) {
        (JsValue::String(a), JsValue::String(b)) => pred(a.cmp(b)),
        (JsValue::BigInt(a), JsValue::BigInt(b)) => pred(a.cmp(b)),
        (JsValue::BigInt(a), JsValue::Number(b)) => {
            if b.is_nan() {
                false
            } else {
                (*a as f64).partial_cmp(b).is_some_and(pred)
            }
        }
        (JsValue::Number(a), JsValue::BigInt(b)) => {
            if a.is_nan() {
                false
            } else {
                a.partial_cmp(&(*b as f64)).is_some_and(pred)
            }
        }
        _ => l.to_number().partial_cmp(&r.to_number()).is_some_and(pred),
    }
}

// ECMAScript parseInt applies ToInt32, then consumes the valid digit prefix.
// Never pass an unchecked guest radix into Rust's digit conversion.
fn js_parse_int(text: &str, radix: f64) -> f64 {
    let mut radix = radix.trunc().rem_euclid(2_f64.powi(32)) as u32;
    let text = text.trim_start();
    let sign = if text.starts_with('-') { -1.0 } else { 1.0 };
    let mut digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if matches!(radix, 0 | 16) {
        if let Some(rest) = digits
            .strip_prefix("0x")
            .or_else(|| digits.strip_prefix("0X"))
        {
            digits = rest;
            radix = 16;
        } else if radix == 0 {
            radix = 10;
        }
    }
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let mut prefix = digits.chars().map_while(|c| c.to_digit(radix));
    let Some(first) = prefix.next() else {
        return f64::NAN;
    };
    sign * prefix.fold(f64::from(first), |n, d| n * f64::from(radix) + f64::from(d))
}

fn normalize_slice_idx(idx: isize, len: isize) -> usize {
    if idx < 0 {
        (len + idx).max(0) as usize
    } else {
        idx.min(len) as usize
    }
}

struct CountingWriter {
    len: usize,
    limit: usize,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self
            .len
            .checked_add(buf.len())
            .filter(|&n| n <= self.limit)
            .ok_or_else(|| std::io::Error::other("limit exceeded"))?;
        self.len = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BoundedBytesWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl Write for BoundedBytesWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self
            .buf
            .len()
            .checked_add(buf.len())
            .filter(|&n| n <= self.limit)
            .ok_or_else(|| std::io::Error::other("limit exceeded"))?;
        self.buf.extend_from_slice(&buf[..next - self.buf.len()]);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(serde::Serialize)]
struct ObservePayloadRef<'a> {
    kind: &'static str,
    reason: &'a str,
    data: &'a Value,
}

fn json_serialized_len_bounded(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    let mut writer = CountingWriter { len: 0, limit };
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.len)
}

/// Execute an async JavaScript function body inside the pure-Rust PTC sandbox.
pub fn execute_ptc_program(source: &str, host: &dyn PtcHostBridge) -> PtcExecutionResult {
    if source.len() > PTC_MAX_SOURCE_BYTES {
        return PtcExecutionResult {
            status: "error",
            value: Value::Null,
            observe_reason: None,
            kept: Vec::new(),
            child_calls: Vec::new(),
            error: Some(format!(
                "PTC source exceeds {PTC_MAX_SOURCE_BYTES} byte limit ({} bytes)",
                source.len()
            )),
            stats: PtcExecutionStats::new("error"),
        };
    }
    let tokens = match tokenize(source) {
        Ok(t) => t,
        Err(e) => {
            return PtcExecutionResult {
                status: "error",
                value: Value::Null,
                observe_reason: None,
                kept: Vec::new(),
                child_calls: Vec::new(),
                error: Some(e),
                stats: PtcExecutionStats::new("error"),
            }
        }
    };
    let mut parser = Parser::new(tokens);
    let stmts = match parser.parse_program() {
        Ok(s) => s,
        Err(e) => {
            return PtcExecutionResult {
                status: "error",
                value: Value::Null,
                observe_reason: None,
                kept: Vec::new(),
                child_calls: Vec::new(),
                error: Some(e),
                stats: PtcExecutionStats::new("error"),
            }
        }
    };

    let mut vm = Vm::new(host);
    let outcome = vm.exec_stmts(&stmts);
    let child_calls = vm.child_receipts;
    let tool_calls = child_calls.len();
    let stats_base = |outcome_label: &str, result_bytes: usize| PtcExecutionStats {
        engine: "tofu_ptc_rust",
        outcome: outcome_label.to_owned(),
        tool_calls,
        successful_tool_calls: vm.successful_tool_calls.min(tool_calls),
        call_stages: vm.call_stages,
        parallel_stages: vm.parallel_stages,
        catalog_searches: vm.catalog_searches,
        result_reads: vm.result_reads,
        steps: vm.steps,
        result_bytes,
        output_bytes: vm.output_bytes,
        truncated_results: vm.truncated_results,
    };

    match outcome {
        Ok(()) => {
            let stats = stats_base("completed", 4);
            PtcExecutionResult {
                status: "ok",
                value: Value::Null,
                observe_reason: None,
                kept: vm.kept,
                child_calls,
                error: None,
                stats,
            }
        }
        Err(EvalSignal::Return(val)) => {
            let serialized = match val {
                JsValue::Promise(state) => match *state {
                    PromiseState::Fulfilled(inner) => inner.to_serde(),
                    PromiseState::Rejected(reason) => {
                        Err(format!("Uncaught rejection: {}", reason.to_js_string()))
                    }
                },
                other => other.to_serde(),
            };
            match serialized {
                Ok(json_val) => {
                    if let Some(encoded_len) =
                        json_serialized_len_bounded(&json_val, PTC_MAX_RESULT_BYTES)
                    {
                        let stats = stats_base("completed", encoded_len);
                        PtcExecutionResult {
                            status: "ok",
                            value: json_val,
                            observe_reason: None,
                            kept: vm.kept,
                            child_calls,
                            error: None,
                            stats,
                        }
                    } else {
                        let stats = stats_base("error", 0);
                        PtcExecutionResult {
                            status: "error",
                            value: Value::Null,
                            observe_reason: None,
                            kept: vm.kept,
                            child_calls,
                            error: Some(format!(
                                "PTC return value exceeds {PTC_MAX_RESULT_BYTES} byte limit"
                            )),
                            stats,
                        }
                    }
                }
                Err(err) => {
                    let stats = stats_base("error", 0);
                    PtcExecutionResult {
                        status: "error",
                        value: Value::Null,
                        observe_reason: None,
                        kept: vm.kept,
                        child_calls,
                        error: Some(err),
                        stats,
                    }
                }
            }
        }
        Err(EvalSignal::Observe { reason, data }) => {
            let obs_payload = ObservePayloadRef {
                kind: "observation",
                reason: &reason,
                data: &data,
            };
            let Some(result_bytes) =
                json_serialized_len_bounded(&obs_payload, PTC_MAX_RESULT_BYTES)
            else {
                let stats = stats_base("error", 0);
                return PtcExecutionResult {
                    status: "error",
                    value: Value::Null,
                    observe_reason: None,
                    kept: vm.kept,
                    child_calls,
                    error: Some(format!(
                        "PTC observe payload exceeds {PTC_MAX_RESULT_BYTES} byte limit"
                    )),
                    stats,
                };
            };
            let stats = stats_base("needs_model", result_bytes);
            PtcExecutionResult {
                status: "observe",
                value: data,
                observe_reason: Some(reason),
                kept: vm.kept,
                child_calls,
                error: None,
                stats,
            }
        }
        Err(EvalSignal::Throw(val)) => {
            let stats = stats_base("error", 0);
            PtcExecutionResult {
                status: "error",
                value: Value::Null,
                observe_reason: None,
                kept: vm.kept,
                child_calls,
                error: Some(format!("Uncaught exception: {}", val.to_js_string())),
                stats,
            }
        }
        Err(EvalSignal::Fatal(msg)) => {
            let stats = stats_base("error", 0);
            PtcExecutionResult {
                status: "error",
                value: Value::Null,
                observe_reason: None,
                kept: vm.kept,
                child_calls,
                error: Some(msg),
                stats,
            }
        }
        Err(EvalSignal::Break | EvalSignal::Continue) => {
            let stats = stats_base("error", 0);
            PtcExecutionResult {
                status: "error",
                value: Value::Null,
                observe_reason: None,
                kept: vm.kept,
                child_calls,
                error: Some("SyntaxError: illegal break/continue outside loop".into()),
                stats,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBridge;

    #[test]
    fn ptc_workflow_nested_updates_keep_grouped_rows_and_evaluate_keys_once() {
        let result = execute_ptc_program(
            r#"
            const report = {groups:{}, tally:[{count:0}]};
            const rows = ["a","b","a"];
            let n = 0;
            for(const key of rows) {
                (report.groups[key] = report.groups[key] || []).push(n++);
                report.tally[0].count += 1;
            }
            let i = 0;
            report.groups.a[i++]++;
            report.groups.a.push((await tools.invoke("echo_num",{n:1})).v);
            return [report,i,n];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!([{"groups":{"a":[1,2,10],"b":[1]},"tally":[{"count":3}]},1,3]),
            "{:?}",
            result.error
        );
        assert_eq!(result.stats.tool_calls, 1);
        let unknown = execute_ptc_program("let o={}; o.missing.rows = [1]; return o;", &MockBridge);
        assert_eq!(unknown.status, "error");
    }

    #[test]
    fn ptc_workflow_resolves_writable_locations_before_child_effects() {
        let updated = execute_ptc_program(
            r#"
            const groups = {"10":[]};
            groups[(await tools.invoke("echo_num", {n:1})).v].push("kept");
            const cells = [4]; cells[cells.length] = 7;
            return [groups, cells, cells[0.5] === undefined, cells["01"] === undefined];
            "#,
            &MockBridge,
        );
        assert_eq!(updated.stats.tool_calls, 1);
        assert_eq!(updated.value, json!([{"10":["kept"]}, [4,7], true, true]));
        for target in ["x.missing.rows", "x.a[2]", "x.a[0.5]", "x.a['01']"] {
            let program = format!(
                r#"let x={{a:[0]}}; {target} = await tools.invoke("echo_num", {{n:1}}); return x;"#
            );
            let failed = execute_ptc_program(&program, &MockBridge);
            assert_eq!(failed.status, "error", "{target}");
            assert_eq!(failed.stats.tool_calls, 0, "{target}");
        }
    }

    #[test]
    fn ptc_workflow_declarations_and_callback_bindings_share_patterns() {
        let result = execute_ptc_program(
            r#"
            const orders = [{id:1,qty:2}, {id:2,qty:5}], min = orders[0].qty;
            let selected = 0, total = 0;
            for (let i=0, end=orders.length; i<end; i++) total += orders[i].qty;
            const above = orders.filter(({qty:q}) => q>min).map(({id})=>id);
            const pairs = Object.entries({a: [1], b: [1,2]});
            return [total, above, pairs.filter(([,v]) => v.length>1).map(([k,v]) => k+v.length)];
        "#,
            &MockBridge,
        );
        assert_eq!(result.value, json!([7, [2], ["b2"]]), "{:?}", result.error);
    }

    #[test]
    fn ptc_parse_int_validates_guest_radix_and_reads_only_the_digit_prefix() {
        let result = execute_ptc_program(
            r#"return [parseInt("11",0),parseInt("-0x10"),parseInt("22px",10),isNaN(parseInt("1",1)),isNaN(parseInt("1",37))];"#,
            &MockBridge,
        );
        assert_eq!(result.value, json!([11, -16, 22, true, true]));
    }

    #[test]
    fn ptc_rotating_dates_carry_through_leap_months_and_preserve_aliases() {
        let result = execute_ptc_program(
            r#"
            const d = new Date(2024, 1, 28, 23, 30);
            const alias=d, copy=new Date(d);
            const ret=alias.setUTCDate(alias.getUTCDate()+1);
            const next=d.toISOString();
            d.setUTCMonth(d.getUTCMonth()+1,0);
            d.setUTCDate(0);
            return [ret === Date.parse(next),next,d.toISOString(),copy.toISOString()];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!([
                true,
                "2024-02-29T23:30:00.000Z",
                "2024-01-31T23:30:00.000Z",
                "2024-02-28T23:30:00.000Z"
            ]),
            "{:?}",
            result.error
        );
    }

    #[test]
    fn ptc_defaults_evaluate_left_to_right_on_undefined_only() {
        let result = execute_ptc_program(
            r#"
            function pair(n=3,k=n+2) {return [n,k];}
            const f=(x=false)=>x;
            function guarded(x=process()) {return x;}
            return [pair(),pair(1,0),pair(2,null),f(),f(true),guarded(4)];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!([[3, 5], [1, 0], [2, null], false, true, 4]),
            "{:?}",
            result.error
        );
        let fail = execute_ptc_program(
            "function f(x=require('x')){} try{f();}catch(e){} return 1;",
            &MockBridge,
        );
        assert!(fail.error.unwrap().contains("SecurityError"));
    }

    #[test]
    fn ptc_workflow_deterministic_time_and_window_arithmetic() {
        let result = execute_ptc_program(
            r#"
            const a = new Date("2024-02-29T23:30:00-05:00");
            const b = new Date("2024-03-01T07:00:00Z");
            const start = Math.max(a, Date.parse("2024-03-01T03:00:00Z"));
            return [a.toISOString(), (b-start)/60000, a < b,
                new Date(a.getTime()).getTime() === Date.parse("2024-03-01T04:30:00.000Z"),
                isNaN(Date.parse("not a timestamp")), Date.parse("1970-01-01")];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!(["2024-03-01T04:30:00.000Z", 150, true, true, true, 0]),
            "{:?}",
            result.error
        );
        let now_res = execute_ptc_program("return Date.now();", &MockBridge);
        assert_eq!(now_res.status, "ok", "{:?}", now_res.error);
        assert!(
            now_res
                .value
                .as_f64()
                .is_some_and(|ms| ms > 1_700_000_000_000.0),
            "Date.now() should return epoch ms, got {:?}",
            now_res.value
        );
        for code in [
            "return new Date();",
            "return new Date(0);",
            "return new Date('invalid').toISOString();",
        ] {
            assert_eq!(
                execute_ptc_program(code, &MockBridge).status,
                "error",
                "{code}"
            );
        }
    }

    #[test]
    fn ptc_workflow_set_membership_and_unique_order() {
        let result = execute_ptc_program(
            r#"
            const excluded = new Set(["red", "blue", "red", 1, "1"]);
            const keep = ["red","white","blue"].filter(v => !excluded.has(v));
            return [keep, excluded.size, [...excluded], Array.from(new Set([2,2,1]))];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!([["white"], 4, ["red", "blue", 1, "1"], [2, 1]]),
            "{:?}",
            result.error
        );
    }

    #[test]
    fn ptc_selected_results_keep_host_coverage_without_leaking_source_rows() {
        let result = execute_ptc_program(
            r#"
                const data = await Promise.all([
                  tools.invoke("project",{body:{items:["private"],has_more:true}}),
                  tools.call("project",{body:{hasMore:true}}),
                  tools.invoke("project",{body:{items:[{has_more:true}],partial:false}}),
                  tools.call("project",{body:{partial:"true"}})
                ]);
                await tools.invoke("project",{body:{truncated:true}});
                await tools.call("project",{body:{partial:true}});
                return {count:data[0].items.length, has_more:true};
            "#,
            &MockBridge,
        );
        let payload = result.model_payload();
        assert_eq!(payload["status"], "ok", "{payload}");
        assert_eq!(payload["result"]["count"], 1);
        assert_eq!(
            payload["incompleteSources"],
            json!([
                {"index":0,"signal":"more"},
                {"index":1,"signal":"more"},
                {"index":4,"signal":"truncated"},
                {"index":5,"signal":"partial"}
            ]),
            "{payload}"
        );
        assert!(!payload.to_string().contains("private"));
        assert_eq!(result.stats.tool_calls, 6);
        let local = execute_ptc_program(
            r#"await tools.invoke("project",{body:{has_more:false}});return {has_more:true};"#,
            &MockBridge,
        );
        assert!(local.model_payload().get("incompleteSources").is_none());
    }

    #[test]
    fn ptc_workflow_receipts_keep_success_and_invoke_still_stops() {
        let result = execute_ptc_program(
            r#"
            const rows = await Promise.all([tools.call("echo_num",{n:3}),tools.call("missing",{})]);
            return [await tools.value(rows[0]), rows[1].status];
        "#,
            &MockBridge,
        );
        assert_eq!(
            result.value,
            json!([{"v":30},"error"]),
            "{:?}",
            result.error
        );
        let failed = execute_ptc_program(
            r#"
            await tools.invoke("echo_num",{n:1});
            try { await tools.invoke("missing",{}); } catch (e) { return "ignored"; }
            await tools.invoke("echo_num",{n:2});
        "#,
            &MockBridge,
        );
        assert_eq!(failed.status, "error");
        assert_eq!(failed.stats.tool_calls, 2);
        let payload = failed.model_payload();
        assert_eq!(payload["completedCalls"][0]["name"], "echo_num");
        assert_eq!(
            payload["completedCalls"][0]["call_id"],
            failed.child_calls[0]["call_id"]
        );
        assert!(payload["completedCalls"][0].get("output").is_none());
        assert_eq!(payload["failedCalls"][0]["name"], "missing");
        assert!(payload["hint"].as_str().unwrap().contains("tools.call"));
        let wrong = execute_ptc_program(
            r#"return await tools.invoke("missing",{}).catch(e=>null);"#,
            &MockBridge,
        );
        assert_eq!(wrong.stats.tool_calls, 0);
        assert!(wrong.model_payload()["hint"]
            .as_str()
            .unwrap()
            .contains("tools.call"));
    }
    #[test]
    fn ptc_computed_tool_calls_share_dispatch_order_and_receipts() {
        let code = r#"
            const api = tools;
            let i = 0;
            const names = ["echo_num", "invoke"];
            const [first, second] = await Promise.all([
                api[names[i++]]({n: i}), tools[names[i++]]("echo_num", {n: i})
            ]);
            const orders = await tools['fetch_orders']({});
            return [first.v, second.v, String(orders.items[0].id), i];
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value, json!([10, 20, "9007199254740993", 2]));
        assert_eq!(res.stats.parallel_stages, 1);
        assert_eq!(res.stats.tool_calls, 3);
        assert_eq!(res.stats.successful_tool_calls, 3);
        assert_eq!(res.child_calls[2]["name"], "fetch_orders");
    }

    #[test]
    fn ptc_computed_calls_preserve_receiver_and_failure_boundaries() {
        for code in [r#"await tools["then"]({});"#, "await tools.then({});"] {
            let res = execute_ptc_program(code, &MockBridge);
            assert_eq!(res.status, "error");
            assert!(res.child_calls.is_empty());
        }

        let res = execute_ptc_program(
            r#"const tools = [x => x + 1]; return tools[0](4);"#,
            &MockBridge,
        );
        assert_eq!(res.value, json!(5), "{:?}", res.error);
        assert!(res.child_calls.is_empty());

        let res = execute_ptc_program(
            r#"await tools["missing"]({}); return await tools.echo_num({n: 2});"#,
            &MockBridge,
        );
        assert_eq!(res.status, "error");
        assert_eq!(res.child_calls.len(), 1);
        assert_eq!(res.child_calls[0]["name"], "missing");
        assert_eq!(res.child_calls[0]["is_error"], true);
    }

    impl PtcHostBridge for MockBridge {
        fn is_read_only(&self, tool_name: &str) -> bool {
            tool_name != "mutate_thing"
        }

        fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome {
            match tool_name {
                "project" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: args["body"].to_string(),
                    is_error: false,
                    read_only: true,
                },
                "fetch_orders" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: r#"{"items":[{"id":9007199254740993,"score":92},{"id":9007199254740999,"score":40}]}"#.into(),
                    is_error: false,
                    read_only: true,
                },
                "echo_num" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: json!({"v": args["n"].as_i64().unwrap_or(0) * 10}).to_string(),
                    is_error: false,
                    read_only: true,
                },
                _ => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: "unknown mock tool".into(),
                    is_error: true,
                    read_only: true,
                },
            }
        }

        fn search_catalog(&self, args: &Value) -> Value {
            json!({"status": "ok", "query": args["query"], "items": [{"name": "fetch_orders"}]})
        }
    }

    #[test]
    fn ptc_preserves_64bit_bigint_filters_maps_and_runs_promise_all() {
        let code = r#"
            const data = await tools.invoke("fetch_orders", {});
            const high = data.items.filter(x => x.score > 50).map(x => String(x.id));
            const [a, b] = await Promise.all([
                tools.invoke("echo_num", {n: 2}),
                tools.invoke("echo_num", {n: 5})
            ]);
            const cat = await catalog.search({query: "orders"});
            return { high, sum: a.v + b.v, found: cat.items[0].name };
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value["high"], json!(["9007199254740993"]));
        assert_eq!(res.value["sum"], json!(70));
        assert_eq!(res.value["found"], json!("fetch_orders"));
        assert_eq!(res.child_calls.len(), 3);
    }

    #[test]
    fn ptc_observe_unwinds_through_loops_and_try_catch_finally() {
        let code = r#"
            let reached_finally = false;
            try {
                for (let i = 0; i < 5; i++) {
                    if (i === 2) {
                        tools.observe("needs_human_confirmation", { step: i });
                    }
                }
            } catch (e) {
                return { caught: true };
            } finally {
                reached_finally = true;
            }
            return { reached_finally };
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "observe");
        assert_eq!(
            res.observe_reason.as_deref(),
            Some("needs_human_confirmation")
        );
        assert_eq!(res.value["step"], json!(2));
    }

    #[test]
    fn ptc_sandbox_forbids_imports_and_infinite_loops() {
        let r1 = execute_ptc_program("import fs from 'fs'; return 1;", &MockBridge);
        assert_eq!(r1.status, "error");
        assert!(r1.error.unwrap().contains("SecurityError"));

        let r2 = execute_ptc_program("let x = 0; while (true) { x++; } return x;", &MockBridge);
        assert_eq!(r2.status, "error");
        assert!(r2.error.unwrap().contains("step ceiling"));
    }

    #[test]
    fn ptc_tracks_execution_stats_payload_contract_and_live_hooks() {
        struct HookBridge {
            events: Mutex<Vec<String>>,
        }
        impl PtcHostBridge for HookBridge {
            fn is_read_only(&self, tool_name: &str) -> bool {
                tool_name != "mutate_thing"
            }
            fn invoke_tool(
                &self,
                tool_name: &str,
                args: &Value,
                call_index: usize,
            ) -> PtcChildOutcome {
                match tool_name {
                    "echo_num" => PtcChildOutcome {
                        call_id: format!("c{call_index}"),
                        name: tool_name.into(),
                        output: json!({"v": args["n"].as_i64().unwrap_or(0) * 10}).to_string(),
                        is_error: false,
                        read_only: true,
                    },
                    "truncated_read" => PtcChildOutcome {
                        call_id: format!("c{call_index}"),
                        name: tool_name.into(),
                        output: json!({"truncated": true, "body": "partial"}).to_string(),
                        is_error: false,
                        read_only: true,
                    },
                    _ => PtcChildOutcome {
                        call_id: format!("c{call_index}"),
                        name: tool_name.into(),
                        output: "failed".into(),
                        is_error: true,
                        read_only: true,
                    },
                }
            }
            fn search_catalog(&self, args: &Value) -> Value {
                json!({"status": "ok", "query": args["query"], "items": []})
            }
            fn on_child_start(&self, tool_name: &str, _args: &Value, call_index: usize) {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("start:{tool_name}:{call_index}"));
            }
            fn on_child_finish(&self, outcome: &PtcChildOutcome, call_index: usize) {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("finish:{}:{call_index}", outcome.name));
            }
            fn on_catalog_search(&self, args: &Value, _result: &Value) {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("search:{}", args["query"].as_str().unwrap_or("")));
            }
        }

        let bridge = HookBridge {
            events: Mutex::new(Vec::new()),
        };
        let code = r#"
            const r = await tools.call("truncated_read", {});
            const decoded = tools.value(r);
            const [a, b] = await Promise.all([
                tools.invoke("echo_num", {n: 2}),
                tools.invoke("echo_num", {n: 3})
            ]);
            await catalog.search({query: "files"});
            return { body: decoded.body, sum: a.v + b.v };
        "#;
        let res = execute_ptc_program(code, &bridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.stats.engine, "tofu_ptc_rust");
        assert_eq!(res.stats.outcome, "completed");
        assert_eq!(res.stats.tool_calls, 3);
        assert_eq!(res.stats.successful_tool_calls, 3);
        assert_eq!(res.stats.call_stages, 2);
        assert_eq!(res.stats.parallel_stages, 1);
        assert_eq!(res.stats.catalog_searches, 1);
        assert_eq!(res.stats.result_reads, 1);
        assert_eq!(res.stats.truncated_results, 1);
        assert!(res.stats.steps > 0);
        assert!(res.stats.output_bytes > 0);
        assert!(res.stats.result_bytes > 0);

        let (status, result, stats_json) = res.to_program_output_payload();
        assert_eq!(status, "completed");
        assert_eq!(result, json!({"body": "partial", "sum": 50}));
        assert_eq!(stats_json["engine"], "tofu_ptc_rust");
        assert_eq!(stats_json["outcome"], "completed");
        assert_eq!(stats_json["tool_calls"], 3);
        assert_eq!(stats_json["successful_tool_calls"], 3);
        assert_eq!(stats_json["call_stages"], 2);
        assert_eq!(stats_json["parallel_stages"], 1);
        assert_eq!(stats_json["result_reads"], 1);
        assert_eq!(
            stats_json["result_delivery"]["outputBytes"],
            json!(res.stats.output_bytes)
        );
        assert_eq!(stats_json["result_delivery"]["truncatedResults"], json!(1));
        assert_eq!(serde_json::to_value(&res.stats).unwrap(), stats_json);

        let events = bridge.events.lock().unwrap();
        assert!(events.iter().any(|e| e == "start:truncated_read:0"));
        assert!(events.iter().any(|e| e == "finish:truncated_read:0"));
        assert!(events.iter().any(|e| e == "search:files"));
        assert_eq!(events.iter().filter(|e| e.starts_with("start:")).count(), 3);
        assert_eq!(
            events.iter().filter(|e| e.starts_with("finish:")).count(),
            3
        );
    }

    #[test]
    fn ptc_observe_and_error_output_payloads_match_frontend_contract() {
        let obs = execute_ptc_program(
            r#"tools.observe("tool_not_done", { error: { code: "needs_approval" } });"#,
            &MockBridge,
        );
        let (obs_status, obs_result, obs_stats) = obs.to_program_output_payload();
        assert_eq!(obs_status, "completed");
        assert_eq!(obs_stats["outcome"], "needs_model");
        assert_eq!(obs_result["kind"], "observation");
        assert_eq!(obs_result["reason"], "tool_not_done");
        assert_eq!(obs_result["data"]["error"]["code"], "needs_approval");

        let err = execute_ptc_program(r#"throw "boom";"#, &MockBridge);
        let (err_status, err_result, err_stats) = err.to_program_output_payload();
        assert_eq!(err_status, "error");
        assert_eq!(err_stats["outcome"], "error");
        assert_eq!(err_result["code"], "program_error");
        assert!(err_result["message"]
            .as_str()
            .unwrap()
            .contains("Uncaught exception: boom"));
    }

    struct SizedAndPanicBridge {
        payload_bytes: usize,
        chunk_bytes: usize,
    }

    impl PtcHostBridge for SizedAndPanicBridge {
        fn is_read_only(&self, _tool_name: &str) -> bool {
            true
        }

        fn invoke_tool(
            &self,
            tool_name: &str,
            _args: &Value,
            call_index: usize,
        ) -> PtcChildOutcome {
            match tool_name {
                "big_text" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: "x".repeat(self.payload_bytes),
                    is_error: false,
                    read_only: true,
                },
                "chunk_text" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: "a".repeat(self.chunk_bytes),
                    is_error: false,
                    read_only: true,
                },
                "ok_tool" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: json!({"v": 42}).to_string(),
                    is_error: false,
                    read_only: true,
                },
                "boom" => panic!("simulated parallel child panic"),
                _ => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: "unknown".into(),
                    is_error: true,
                    read_only: true,
                },
            }
        }

        fn search_catalog(&self, _args: &Value) -> Value {
            json!({"items": []})
        }

        fn workflow(&self, method: &str, args: &[Value]) -> Result<PtcLocalResult, String> {
            match (method, args) {
                ("keep", [v]) => Ok(PtcLocalResult::Json(v.clone())),
                _ => Err("retained_result_unavailable".into()),
            }
        }
    }

    #[test]
    fn ptc_rejects_excessive_parser_nesting() {
        let valid = format!("return {}1{};", "(".repeat(10), ")".repeat(10));
        let ok = execute_ptc_program(&valid, &MockBridge);
        assert_eq!(ok.status, "ok", "{:?}", ok.error);
        assert_eq!(ok.value, json!(1));

        for (label, src) in [
            ("parens_4000", "(".repeat(4000) + &")".repeat(4000)),
            (
                "parens_500_val",
                format!("return {}1{};", "(".repeat(500), ")".repeat(500)),
            ),
            (
                "brackets_500",
                format!("return {}1{};", "[".repeat(500), "]".repeat(500)),
            ),
            (
                "blocks_500",
                format!("{}return 1;{}", "{".repeat(500), "}".repeat(500)),
            ),
            (
                "objects_500",
                format!("return ({}1{});", "{a:".repeat(500), "}".repeat(500)),
            ),
            (
                "templates_500",
                format!("return {}1{};", "`${".repeat(500), "}`".repeat(500)),
            ),
            (
                "dead_template_500",
                format!(
                    "if (false) {{ const x = {}1{}; }} return 1;",
                    "`${".repeat(500),
                    "}`".repeat(500)
                ),
            ),
            ("unary_500", format!("return {}true;", "!".repeat(500))),
            ("pow_500", format!("return {}2;", "2**".repeat(500))),
            ("if_500", format!("{}return 1;", "if(1)".repeat(500))),
            (
                "arrow_default_500",
                format!(
                    "const f = (x={}1{}) => x;",
                    "(".repeat(500),
                    ")".repeat(500)
                ),
            ),
        ] {
            let res = execute_ptc_program(&src, &MockBridge);
            assert_eq!(res.status, "error", "expected depth error for {label}");
            assert!(
                res.error
                    .as_deref()
                    .unwrap_or("")
                    .contains("maximum nesting depth exceeded"),
                "{label}: {:?}",
                res.error
            );
        }
    }

    #[test]
    fn ptc_rejects_string_repeat_and_concat_amplification() {
        for (label, code) in [
            (
                "repeat_nested",
                r#"return "a".repeat(10000).repeat(10000).length;"#,
            ),
            ("repeat_over_mib", r#"return "a".repeat(2000000).length;"#),
            ("repeat_inf", r#"return "a".repeat(Infinity).length;"#),
            (
                "add_double",
                r#"let s = "a"; for (let i = 0; i < 30; i++) s = s + s; return s.length;"#,
            ),
            (
                "add_assign_double",
                r#"let s = "a"; for (let i = 0; i < 30; i++) s += s; return s.length;"#,
            ),
            (
                "template_double",
                r#"let s = "a"; for (let i = 0; i < 30; i++) s = `${s}${s}`; return s.length;"#,
            ),
            (
                "stringify_double",
                r#"let s = "\\"; for (let i = 0; i < 30; i++) s = JSON.stringify(s); return s.length;"#,
            ),
        ] {
            let res = execute_ptc_program(code, &MockBridge);
            assert_eq!(res.status, "error", "expected overflow error for {label}");
            assert!(
                res.error.as_deref().unwrap_or("").contains("RangeError"),
                "{label}: {:?}",
                res.error
            );
        }

        let ok = execute_ptc_program(
            r#"return ["".repeat(Infinity), "a".repeat(20000).length];"#,
            &MockBridge,
        );
        assert_eq!(ok.status, "ok", "{:?}", ok.error);
        assert_eq!(ok.value, json!(["", 20000]));
    }

    #[test]
    fn ptc_rejects_array_and_replace_all_amplification() {
        for (label, code) in [
            (
                "concat_num",
                r#"let a = [1]; for (let i = 0; i < 30; i++) a = a.concat(a); return a.length;"#,
            ),
            (
                "concat_str",
                r#"const s = "a".repeat(600000); return [s].concat([s]).length;"#,
            ),
            (
                "flat_json",
                r#"const row = "[" + "1,".repeat(4000) + "1]"; const nested = JSON.parse("[" + row + "," + row + "," + row + "]"); return nested.flat().length;"#,
            ),
            (
                "join_sep",
                r#"const a = Array.from("a".repeat(1000)); return a.join("x".repeat(2000)).length;"#,
            ),
            (
                "join_items",
                r#"const s = "a".repeat(300000); const a = [s, s, s]; return a.join("x".repeat(200000)).length;"#,
            ),
            (
                "array_tree",
                r#"let a = [1]; for (let i = 0; i < 30; i++) a = [a, a]; return a.length;"#,
            ),
            (
                "array_spread",
                r#"let a = [1]; for (let i = 0; i < 30; i++) a = [...a, ...a]; return a.length;"#,
            ),
            (
                "object_tree",
                r#"let o = {x: 1}; for (let i = 0; i < 30; i++) o = {a: o, b: o}; return o.a.x;"#,
            ),
            (
                "replace_all_str",
                r#"const s = "a".repeat(10000); return s.replaceAll("a", s).length;"#,
            ),
            (
                "replace_all_empty",
                r#"const s = "a".repeat(10000); return s.replaceAll("", "x".repeat(200)).length;"#,
            ),
            (
                "replace_single_str",
                r#"const s = "a".repeat(600000); return s.replace("a", s).length;"#,
            ),
            (
                "replace_all_re",
                r#"const s = "a".repeat(10000); return s.replace(/a/g, s).length;"#,
            ),
            (
                "replace_re_backref",
                r#"const s = "a".repeat(50000); return s.replace(/.+/, "$0".repeat(100)).length;"#,
            ),
        ] {
            let res = execute_ptc_program(code, &MockBridge);
            assert_eq!(res.status, "error", "expected overflow error for {label}");
            assert!(
                res.error.as_deref().unwrap_or("").contains("RangeError"),
                "{label}: {:?}",
                res.error
            );
        }

        let backref_ok = execute_ptc_program(
            r#"return ["ab".replace(/(a)(b)/, "$2-$1-$$"), "ab".replace(/(?<first>a)(b)/, "${first}-$2")];"#,
            &MockBridge,
        );
        assert_eq!(backref_ok.status, "ok", "{:?}", backref_ok.error);
        assert_eq!(backref_ok.value, json!(["b-a-$", "a-b"]));
    }

    #[test]
    fn ptc_rejects_bigint_i128_min_div_rem_overflow() {
        let div = execute_ptc_program(
            r#"return BigInt("-170141183460469231731687303715884105728") / -1n;"#,
            &MockBridge,
        );
        assert_eq!(div.status, "error");
        assert!(
            div.error
                .as_deref()
                .unwrap_or("")
                .contains("RangeError: BigInt division overflow"),
            "{:?}",
            div.error
        );

        let rem = execute_ptc_program(
            r#"return BigInt("-170141183460469231731687303715884105728") % -1n;"#,
            &MockBridge,
        );
        assert_eq!(rem.status, "error");
        assert!(
            rem.error
                .as_deref()
                .unwrap_or("")
                .contains("RangeError: BigInt division overflow"),
            "{:?}",
            rem.error
        );

        let zero = execute_ptc_program(r#"return 10n / 0n;"#, &MockBridge);
        assert_eq!(zero.status, "error");
        assert!(
            zero.error
                .as_deref()
                .unwrap_or("")
                .contains("Division by zero"),
            "{:?}",
            zero.error
        );

        let half = execute_ptc_program(
            r#"return String(BigInt("-170141183460469231731687303715884105728") / 2n);"#,
            &MockBridge,
        );
        assert_eq!(half.status, "ok", "{:?}", half.error);
        assert_eq!(half.value, json!((i128::MIN / 2).to_string()));
    }

    #[test]
    fn ptc_rejects_oversized_observe_and_keep_and_charges_set_steps() {
        let bridge = SizedAndPanicBridge {
            payload_bytes: 2 * PTC_MAX_RESULT_BYTES,
            chunk_bytes: 600_000,
        };

        let obs = execute_ptc_program(
            r#"try { const big = await tools.invoke("big_text", {}); tools.observe("dump", big); } catch (e) { return "caught"; }"#,
            &bridge,
        );
        assert_eq!(obs.status, "error", "expected oversized observe error");
        assert!(
            obs.error
                .as_deref()
                .unwrap_or("")
                .contains("PTC observe payload exceeds"),
            "{:?}",
            obs.error
        );

        let obs_wrapper =
            execute_ptc_program(r#"tools.observe("r", "a".repeat(1048576));"#, &MockBridge);
        assert_eq!(obs_wrapper.status, "error");

        let keep_single = execute_ptc_program(
            r#"const big = await tools.invoke("big_text", {}); tools.keep(big);"#,
            &bridge,
        );
        assert_eq!(keep_single.status, "error", "expected oversized keep error");
        assert!(
            keep_single
                .error
                .as_deref()
                .unwrap_or("")
                .contains("tools.keep exceeds"),
            "{:?}",
            keep_single.error
        );

        let keep_cum = execute_ptc_program(
            r#"const c = await tools.invoke("chunk_text", {}); tools.keep(c); tools.keep(c);"#,
            &bridge,
        );
        assert_eq!(
            keep_cum.status, "error",
            "expected cumulative oversized keep error"
        );
        assert!(
            keep_cum
                .error
                .as_deref()
                .unwrap_or("")
                .contains("tools.keep exceeds"),
            "{:?}",
            keep_cum.error
        );
        assert_eq!(keep_cum.kept.len(), 1);

        let set_steps = execute_ptc_program(
            r#"const c = await tools.invoke("chunk_text", {}); return new Set(c).size;"#,
            &bridge,
        );
        assert_eq!(set_steps.status, "error", "expected Set(str) step error");
        assert!(
            set_steps
                .error
                .as_deref()
                .unwrap_or("")
                .contains("step ceiling"),
            "{:?}",
            set_steps.error
        );

        let set_small = execute_ptc_program(r#"return new Set("abca").size;"#, &MockBridge);
        assert_eq!(set_small.status, "ok", "{:?}", set_small.error);
        assert_eq!(set_small.value, json!(3));

        let arr_from = execute_ptc_program(
            r#"const c = await tools.invoke("chunk_text", {}); return Array.from(c).length;"#,
            &bridge,
        );
        assert_eq!(arr_from.status, "error");

        let split_empty = execute_ptc_program(
            r#"const c = await tools.invoke("chunk_text", {}); return c.split("").length;"#,
            &bridge,
        );
        assert_eq!(split_empty.status, "error");

        let lazy_for_of = execute_ptc_program(
            r#"const c = await tools.invoke("chunk_text", {}); let first = ""; for (const ch of c) { first = ch; break; } return first;"#,
            &bridge,
        );
        assert_eq!(lazy_for_of.status, "ok", "{:?}", lazy_for_of.error);
        assert_eq!(lazy_for_of.value, json!("a"));
    }

    #[test]
    fn ptc_allows_large_tool_output_within_ceiling_and_blocks_amplification() {
        let bridge = SizedAndPanicBridge {
            payload_bytes: 2 * PTC_MAX_RESULT_BYTES,
            chunk_bytes: 600_000,
        };

        let ok = execute_ptc_program(
            r#"
            const big = await tools.invoke("big_text", {});
            const plus_one = big + "!";
            const replaced = big.replace("x", "y").slice(0, 2);
            const obj = { body: big };
            const overwritten = { ...obj, ...obj };
            return [plus_one.length, replaced, overwritten.body.length];
            "#,
            &bridge,
        );
        assert_eq!(ok.status, "ok", "{:?}", ok.error);
        assert_eq!(
            ok.value,
            json!([2 * PTC_MAX_RESULT_BYTES + 1, "yx", 2 * PTC_MAX_RESULT_BYTES])
        );

        let amp = execute_ptc_program(
            r#"const big = await tools.invoke("big_text", {}); return big.repeat(2).length;"#,
            &bridge,
        );
        assert_eq!(amp.status, "error");
        assert!(
            amp.error.as_deref().unwrap_or("").contains("RangeError"),
            "{:?}",
            amp.error
        );

        let ret_big = execute_ptc_program(r#"return await tools.invoke("big_text", {});"#, &bridge);
        assert_eq!(ret_big.status, "error");
    }

    #[test]
    fn ptc_caches_regex_per_vm_and_enforces_size_limit() {
        let mut vm = Vm::new(&MockBridge);
        assert!(vm.compile_regex("foo+", "i").is_ok());
        assert!(vm.compile_regex("foo+", "i").is_ok());
        assert_eq!(vm.regex_cache.len(), 1);
        assert!(vm.compile_regex("foo+", "").is_ok());
        assert_eq!(vm.regex_cache.len(), 2);

        let too_big = execute_ptc_program(
            r#"return RegExp("\\w{5000}", "").test("abc");"#,
            &MockBridge,
        );
        assert_eq!(too_big.status, "error", "expected regex size limit error");
        assert!(
            too_big.error.as_deref().unwrap_or("").contains("limit"),
            "{:?}",
            too_big.error
        );
    }

    #[test]
    fn ptc_charges_steps_in_array_join_concat_flat_sort() {
        let res = execute_ptc_program(
            r#"
            const a = Array.from("a".repeat(2000));
            const b = a.concat(a);
            const c = [a, a].flat();
            const d = a.join(",");
            const e = a.sort();
            return [b.length, c.length, d.length, e.length];
            "#,
            &MockBridge,
        );
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value, json!([4000, 4000, 3999, 2000]));
        assert!(res.stats.steps > 10_000, "steps={}", res.stats.steps);
    }

    #[test]
    fn ptc_catches_panicking_child_thread_in_promise_all() {
        let bridge = SizedAndPanicBridge {
            payload_bytes: 0,
            chunk_bytes: 0,
        };

        let call_res = execute_ptc_program(
            r#"
            const [a, b] = await Promise.all([
                tools.call("ok_tool", {}),
                tools.call("boom", {})
            ]);
            return [a.status, b.status, b.is_error, b.name];
            "#,
            &bridge,
        );
        assert_eq!(call_res.status, "ok", "{:?}", call_res.error);
        assert_eq!(call_res.value, json!(["ok", "error", true, "boom"]));

        let invoke_res = execute_ptc_program(
            r#"
            return await Promise.all([
                tools.invoke("ok_tool", {}),
                tools.invoke("boom", {})
            ]);
            "#,
            &bridge,
        );
        assert_eq!(invoke_res.status, "error");
        assert!(
            invoke_res
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Child tool 'boom' failed"),
            "{:?}",
            invoke_res.error
        );
    }

    #[test]
    fn ptc_standard_string_date_console_and_bigint_serialization() {
        let res = execute_ptc_program(
            r#"
            console.log("debug", 1, { ok: true });
            console.warn("warn");
            console.error("err");
            const s = "ab-cd-ab";
            const ts = Date.now();
            const bigI64 = 9007199254740993n;
            const bigU64 = 18446744073709551615n;
            const huge = 170141183460469231731687303715884105727n;
            const serialized = JSON.stringify({ id: bigI64, u: bigU64, huge });
            return {
                lastIdxAll: s.lastIndexOf("ab"),
                lastIdxBound: s.lastIndexOf("ab", 4),
                lastIdxMiss: s.lastIndexOf("zz"),
                lastIdxEmpty: s.lastIndexOf("", 3),
                padS: "7".padStart(4, "0"),
                padSDefault: "x".padStart(3),
                padE: "7".padEnd(4, "._"),
                charAt0: "héllo".charAt(1),
                charAtOob: "hi".charAt(9),
                atNeg: "héllo".at(-1),
                atPos: "héllo".at(1),
                atOob: "hi".at(-9) === undefined,
                cmpLt: "apple".localeCompare("banana"),
                cmpEq: "same".localeCompare("same"),
                cmpGt: "zeta".localeCompare("alpha"),
                searchRe: "foo-42-bar".search(/\d+/),
                searchStr: "foo-42-bar".search("42"),
                searchMiss: "foo".search(/\d+/),
                nowPositive: ts > 1700000000000,
                bigI64,
                bigU64,
                huge,
                serialized,
            };
            "#,
            &MockBridge,
        );
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value["lastIdxAll"], 6);
        assert_eq!(res.value["lastIdxBound"], 0);
        assert_eq!(res.value["lastIdxMiss"], -1);
        assert_eq!(res.value["lastIdxEmpty"], 3);
        assert_eq!(res.value["padS"], "0007");
        assert_eq!(res.value["padSDefault"], "  x");
        assert_eq!(res.value["padE"], "7._.");
        assert_eq!(res.value["charAt0"], "é");
        assert_eq!(res.value["charAtOob"], "");
        assert_eq!(res.value["atNeg"], "o");
        assert_eq!(res.value["atPos"], "é");
        assert_eq!(res.value["atOob"], true);
        assert_eq!(res.value["cmpLt"], -1);
        assert_eq!(res.value["cmpEq"], 0);
        assert_eq!(res.value["cmpGt"], 1);
        assert_eq!(res.value["searchRe"], 4);
        assert_eq!(res.value["searchStr"], 4);
        assert_eq!(res.value["searchMiss"], -1);
        assert_eq!(res.value["nowPositive"], true);
        assert_eq!(res.value["bigI64"], json!(9_007_199_254_740_993_i64));
        assert_eq!(res.value["bigU64"], json!(u64::MAX));
        assert_eq!(
            res.value["huge"],
            json!("170141183460469231731687303715884105727")
        );
        assert!(res.value["serialized"]
            .as_str()
            .unwrap()
            .contains("9007199254740993"));

        // padStart/padEnd must still respect the VM byte ceiling.
        let oom = execute_ptc_program(r#"return "a".padStart(5000000, "x");"#, &MockBridge);
        assert_eq!(oom.status, "error");
        assert!(
            oom.error.as_deref().unwrap_or("").contains("RangeError"),
            "{:?}",
            oom.error
        );
    }

    #[test]
    fn ptc_js_modern_syntax_and_stdlib_edge_cases() {
        let code = r#"
            // 1. Template literal with quoted braces & nested template
            const obj = {"a}b": "ok"};
            const t1 = `${true ? "}" : "{"}-${obj["a}b"]}-${`nested ${1 + 2}`}`;

            // 2. Rest parameters in function & arrow
            function collect(head, ...tail) { return [head, tail]; }
            const sumAll = (...nums) => nums.reduce((a, b) => a + b, 0);

            // 3. String.substring clamping and swap (distinct from slice)
            const sub1 = "abcdef".substring(4, 1);
            const sub2 = "abcdef".substring(-3, 2);

            // 4. String.split with regex, capture groups, and limit
            const sp1 = "a12b34c".split(/\d+/);
            const sp2 = "a12b34c".split(/\d+/, 2);
            const sp3 = "a12b".split(/(\d+)/);

            // 5. String.replace / replaceAll with callback
            const rp1 = "foo 3 bar 7".replace(/\d+/g, (m, off) => String(Number(m) * 2) + "@" + off);
            const rp2 = "ab-ab".replaceAll("ab", (m, off) => m.toUpperCase() + off);

            // 6. Array.from(arrayLike, mapFn)
            const af1 = Array.from({ length: 4 }, (_, i) => i * 10);
            const af2 = Array.from("hi", (ch, i) => ch + i);

            // 7. new Promise, Promise.resolve/reject, .then/.catch/.finally, allSettled/race/any
            const p1 = await new Promise((resolve) => resolve(21))
                .then(x => x * 2)
                .finally(() => "ignored_return");
            const pFinallyErr = await Promise.resolve("ok")
                .finally(() => { throw "finally_ran"; })
                .catch(e => e);
            const p2 = await Promise.reject("boom").catch(e => "caught:" + e);
            const settled = await Promise.allSettled([
                Promise.resolve("ok"),
                Promise.reject("bad"),
                tools.call("echo_num", { n: 2 }),
            ]);
            const raced = await Promise.race([Promise.resolve("first"), Promise.resolve("second")]);
            const anyOk = await Promise.any([Promise.reject("e1"), Promise.resolve("winner")]);

            return {
                t1,
                restFn: collect(1, 2, 3),
                restArrow: sumAll(1, 2, 3, 4),
                sub1, sub2,
                sp1, sp2, sp3,
                rp1, rp2,
                af1, af2,
                p1, pFinallyErr, p2,
                settledStatuses: settled.map(s => s.status),
                settledVal0: settled[0].value,
                settledReason1: settled[1].reason,
                raced, anyOk,
            };
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value["t1"], "}-ok-nested 3");
        assert_eq!(res.value["restFn"], json!([1, [2, 3]]));
        assert_eq!(res.value["restArrow"], json!(10));
        assert_eq!(res.value["sub1"], "bcd");
        assert_eq!(res.value["sub2"], "ab");
        assert_eq!(res.value["sp1"], json!(["a", "b", "c"]));
        assert_eq!(res.value["sp2"], json!(["a", "b"]));
        assert_eq!(res.value["sp3"], json!(["a", "12", "b"]));
        assert_eq!(res.value["rp1"], "foo 6@4 bar 14@10");
        assert_eq!(res.value["rp2"], "AB0-AB3");
        assert_eq!(res.value["af1"], json!([0, 10, 20, 30]));
        assert_eq!(res.value["af2"], json!(["h0", "i1"]));
        assert_eq!(res.value["p1"], json!(42));
        assert_eq!(res.value["pFinallyErr"], "finally_ran");
        assert_eq!(res.value["p2"], "caught:boom");
        assert_eq!(
            res.value["settledStatuses"],
            json!(["fulfilled", "rejected", "fulfilled"])
        );
        assert_eq!(res.value["settledVal0"], "ok");
        assert_eq!(res.value["settledReason1"], "bad");
        assert_eq!(res.value["raced"], "first");
        assert_eq!(res.value["anyOk"], "winner");
    }

    #[test]
    fn ptc_supports_tagged_template_literals_and_string_raw() {
        let code = r#"
            const s = String.raw;
            const w = "packages/tofu-research/src/research/writing_craft.rs";
            const edits = [[
                w,
                'old',
                s`    if !is_appendix_section_id(&sid) {\n        lint_reader_load(latex, &mut findings);\n    }`,
            ]];
            const directRaw = String.raw`line1\n\u{2014} ${2 + 3} \d+`;
            const callRaw = String.raw({ raw: ['a\\nb', 'c'] }, 42);
            const aliasCallRaw = s({ raw: ['x\\ty', 'z'] }, '!');
            const tag = (parts, ...vals) =>
                parts.map((p, i) => p.toUpperCase() + (i < vals.length ? `[${vals[i]}]` : '')).join('');
            const tagged = tag`hello ${'world'}!`;
            const plain = `cooked\n${1 + 2}`;
            return {
                editTarget: edits[0][2],
                directRaw,
                callRaw,
                aliasCallRaw,
                tagged,
                plain,
            };
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(
            res.value["editTarget"],
            "    if !is_appendix_section_id(&sid) {\\n        lint_reader_load(latex, &mut findings);\\n    }"
        );
        assert_eq!(res.value["directRaw"], "line1\\n\\u{2014} 5 \\d+");
        assert_eq!(res.value["callRaw"], "a\\nb42c");
        assert_eq!(res.value["aliasCallRaw"], "x\\ty!z");
        assert_eq!(res.value["tagged"], "HELLO [world]!");
        assert_eq!(res.value["plain"], "cooked\n3");
    }

    #[test]
    fn ptc_supports_es6_destructuring_rest_optional_call_bitwise_computed_keys_and_sequence() {
        let code = r#"
            // 1. Object & array rest destructuring + defaults + nesting + computed key
            const dynKey = "extra";
            const src = { a: 1, b: 2, [dynKey]: 9, nested: { x: 42 }, tail1: "t1", tail2: "t2" };
            const { a, b: renamedB, missing = 7, [dynKey]: dynVal, nested: { x, y = 99 }, ...objRest } = src;
            const [first, , third = 30, [innerA, ...innerRest], ...arrRest] = [10, 20, undefined, [1, 2, 3], 4, 5];
            const arrowDestruct = ({ keep, ...others }) => ({ keep, restKeys: Object.keys(others) });

            // 2. Optional calls `fn?.()`, `obj.method?.()`, `obj[k]?.()` with argument short-circuit
            let sideEffects = 0;
            const bump = () => (++sideEffects, 123);
            const nilFn = null;
            const undefFn = undefined;
            const add1 = (n) => n + 1;
            const holder = {
                ok(v) { return v * 3; },
                async asyncOk(v) { return v + 10; },
                none: undefined,
                [dynKey](v) { return v - 1; },
            };
            const opt1 = nilFn?.(bump());
            const opt2 = undefFn?.(bump());
            const opt3 = holder.missing?.(bump());
            const opt4 = holder.none?.(bump());
            const opt5 = holder[("no_such")]?.(bump());
            const opt6 = add1?.(41);
            const opt7 = holder.ok?.(7);
            const opt8 = await holder.asyncOk?.(5);
            const opt9 = holder[dynKey]?.(10);

            // 3. Bitwise operators, precedence, 32-bit ToInt32/ToUint32, compound & logical assigns
            let mask = 0b0 || (1 << 0);
            mask |= 1 << 3;
            mask &= 0xff;
            mask ^= 1 << 1;
            const shifted = (-1 >>> 0);
            const signedShift = (-16 >> 2);
            const bitNot = (~0);
            const floorBit = (3.9 | 0);
            let rem = 17;
            rem %= 5;
            let lazyVal = null;
            lazyVal ??= 55;
            lazyVal ??= bump();
            let orVal = 0;
            orVal ||= 88;
            orVal ||= bump();
            let andVal = 1;
            andVal &&= 99;
            let zeroAnd = 0;
            zeroAnd &&= bump();

            // 4. Sequence (comma) expressions & prefix ++/--
            const counts = ["a", "b", "a", "c", "a"].reduce((acc, ch) => (acc[ch] = (acc[ch] || 0) + 1, acc), {});
            let p = 5;
            const preInc = ++p;
            const preDec = --p;
            let loopSum = 0;
            for (let i = 0, j = 3; i < j; i++, j--) {
                loopSum += i * 10 + j;
            }

            return {
                a, renamedB, missing, dynVal, x, y, objRest,
                first, third, innerA, innerRest, arrRest,
                arrowOut: arrowDestruct({ keep: "k", u: 1, v: 2 }),
                optNil: opt1 === undefined && opt2 === undefined && opt3 === undefined && opt4 === undefined && opt5 === undefined,
                sideEffects,
                opt6, opt7, opt8, opt9,
                mask, shifted, signedShift, bitNot, floorBit, rem,
                lazyVal, orVal, andVal, zeroAnd,
                counts, preInc, preDec, p, loopSum,
            };
        "#;
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "ok", "{:?}", res.error);
        assert_eq!(res.value["a"], json!(1));
        assert_eq!(res.value["renamedB"], json!(2));
        assert_eq!(res.value["missing"], json!(7));
        assert_eq!(res.value["dynVal"], json!(9));
        assert_eq!(res.value["x"], json!(42));
        assert_eq!(res.value["y"], json!(99));
        assert_eq!(res.value["objRest"], json!({"tail1": "t1", "tail2": "t2"}));
        assert_eq!(res.value["first"], json!(10));
        assert_eq!(res.value["third"], json!(30));
        assert_eq!(res.value["innerA"], json!(1));
        assert_eq!(res.value["innerRest"], json!([2, 3]));
        assert_eq!(res.value["arrRest"], json!([4, 5]));
        assert_eq!(
            res.value["arrowOut"],
            json!({"keep": "k", "restKeys": ["u", "v"]})
        );
        assert_eq!(res.value["optNil"], json!(true));
        assert_eq!(
            res.value["sideEffects"],
            json!(0),
            "short-circuited optional calls and logical assigns must not evaluate RHS/args"
        );
        assert_eq!(res.value["opt6"], json!(42));
        assert_eq!(res.value["opt7"], json!(21));
        assert_eq!(res.value["opt8"], json!(15));
        assert_eq!(res.value["opt9"], json!(9));
        assert_eq!(res.value["mask"], json!(1 | 8 | 2));
        assert_eq!(res.value["shifted"], json!(4_294_967_295u64));
        assert_eq!(res.value["signedShift"], json!(-4));
        assert_eq!(res.value["bitNot"], json!(-1));
        assert_eq!(res.value["floorBit"], json!(3));
        assert_eq!(res.value["rem"], json!(2));
        assert_eq!(res.value["lazyVal"], json!(55));
        assert_eq!(res.value["orVal"], json!(88));
        assert_eq!(res.value["andVal"], json!(99));
        assert_eq!(res.value["zeroAnd"], json!(0));
        assert_eq!(res.value["counts"], json!({"a": 3, "b": 1, "c": 1}));
        assert_eq!(res.value["preInc"], json!(6));
        assert_eq!(res.value["preDec"], json!(5));
        assert_eq!(res.value["p"], json!(5));
        assert_eq!(res.value["loopSum"], json!(15));
    }
}

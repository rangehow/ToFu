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

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};

mod builtins;
mod paper_verification;
#[cfg(test)]
mod tests;
mod value_ops;
#[cfg(test)]
mod w3a_tests;
use builtins::{JsDate, JsSet};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use value_ops::{
    accumulate_bytes_with_active, check_array_assign_bytes, check_object_entry_with_active,
    cmp_bigint_f64, expand_ecma_replacement_bounded, from_exact_json_tracked, from_serde_tracked,
    js_value_to_string_iter, object_map_bytes_with_active, to_serde_iter, EnvFrame, JsArray,
    JsObject, JsPromise, JsPromiseSettler,
};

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

    /// Cooperative cancellation probe checked in `Vm::tick()` and before child dispatch.
    fn is_cancelled(&self) -> bool {
        false
    }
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
    Regex(String, String),
    Array(JsArray),
    Object(JsObject),
    Function(Rc<JsFunc>),
    Date(Rc<std::cell::Cell<JsDate>>),
    Set(JsSet),
    Promise(JsPromise),
    PromiseSettler {
        state: JsPromiseSettler,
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

#[derive(Debug)]
struct JsFunc {
    params: Vec<Parameter>,
    body: Vec<Stmt>,
    env: RefCell<Option<Rc<EnvFrame>>>,
}

impl JsValue {
    fn to_serde(&self) -> Result<Value, String> {
        to_serde_iter(self)
    }

    fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::BigInt(b) => *b != 0,
            Self::String(s) => !s.is_empty(),
            Self::Regex(_, _)
            | Self::Array(_)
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
        js_value_to_string_iter(self)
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
            | Self::Regex(_, _)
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
            (Self::Array(a), Self::Array(b)) => a.ptr_eq(b),
            (Self::Object(a), Self::Object(b)) => a.ptr_eq(b),
            (Self::Date(a), Self::Date(b)) => Rc::ptr_eq(a, b),
            (Self::Set(a), Self::Set(b)) => a.ptr_eq(b),
            (Self::Function(a), Self::Function(b)) => Rc::ptr_eq(a, b),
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
                cmp_bigint_f64(*a, *b) == Some(std::cmp::Ordering::Equal)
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
        accumulate_bytes_with_active(self, limit, total, None)
    }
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
                    let Some(expr_end) = scan_template_expr_end(bytes, expr_start)? else {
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
/// Iterative with an explicit stack bounded by `PTC_MAX_CALL_DEPTH` to avoid stack overflow.
fn scan_template_expr_end(bytes: &[u8], start: usize) -> Result<Option<usize>, String> {
    enum Mode {
        Expr { brace_depth: usize },
        Template,
    }
    let n = bytes.len();
    let mut i = start;
    let mut stack = vec![Mode::Expr { brace_depth: 1 }];
    let mut expr_nesting = 1usize;
    while i < n {
        match stack.last_mut() {
            Some(Mode::Expr { brace_depth }) => match bytes[i] {
                b'{' => {
                    *brace_depth += 1;
                    i += 1;
                }
                b'}' => {
                    *brace_depth -= 1;
                    if *brace_depth == 0 {
                        stack.pop();
                        expr_nesting = expr_nesting.saturating_sub(1);
                        if stack.is_empty() {
                            return Ok(Some(i));
                        }
                    }
                    i += 1;
                }
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    i += 1;
                    while i < n {
                        if bytes[i] == b'\\' {
                            i = (i + 2).min(n);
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
                    stack.push(Mode::Template);
                    i += 1;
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
            },
            Some(Mode::Template) => match bytes[i] {
                b'\\' => {
                    i = (i + 2).min(n);
                }
                b'$' if i + 1 < n && bytes[i + 1] == b'{' => {
                    expr_nesting += 1;
                    if expr_nesting > PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "SyntaxError: maximum nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    stack.push(Mode::Expr { brace_depth: 1 });
                    i += 2;
                }
                b'`' => {
                    stack.pop();
                    i += 1;
                }
                _ => i += 1,
            },
            None => return Ok(None),
        }
    }
    Ok(None)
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
        name: Option<String>,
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
                    name: None,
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
                    return Ok(Some(Expr::Arrow {
                        name: None,
                        params,
                        body,
                    }));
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

    // Precedence climbing bounds both recursion and left-associative AST spine
    // height to `PTC_MAX_CALL_DEPTH` so deeply chained expressions never overflow
    // the Rust thread stack during parsing, evaluation, or drop.
    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        let saved_depth = self.depth;
        let res = (|| -> Result<Expr, String> {
            while let Some((op, prec, right_assoc)) = Self::binary_op_prec(self.peek()) {
                if prec < min_prec {
                    break;
                }
                if self.depth >= PTC_MAX_CALL_DEPTH {
                    return Err(format!(
                        "SyntaxError: maximum nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                    ));
                }
                self.depth += 1;
                self.pos += 1;
                let next_min = if right_assoc { prec } else { prec + 1 };
                let right = self.parse_binary(next_min)?;
                left = Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        res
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
        let saved_depth = self.depth;
        let res = (|| -> Result<Expr, String> {
            loop {
                if !matches!(
                    self.peek(),
                    Token::Dot
                        | Token::QuestionDot
                        | Token::LBracket
                        | Token::LParen
                        | Token::Template(_)
                        | Token::PlusPlus
                        | Token::MinusMinus
                ) {
                    break;
                }
                if self.depth >= PTC_MAX_CALL_DEPTH {
                    return Err(format!(
                        "SyntaxError: maximum nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                    ));
                }
                self.depth += 1;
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
                            return Err("SyntaxError: expected template literal".into());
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
        })();
        self.depth = saved_depth;
        res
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
                    let fn_name = if let Token::Ident(n) = self.peek() {
                        let name = n.clone();
                        self.pos += 1;
                        Some(name)
                    } else {
                        None
                    };
                    let params = self.parse_param_list()?;
                    let body = self.parse_block()?;
                    Ok(Expr::Arrow {
                        name: fn_name,
                        params,
                        body,
                    })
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
                                Expr::Arrow {
                                    name: None,
                                    params,
                                    body,
                                }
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
                                Expr::Arrow {
                                    name: None,
                                    params,
                                    body,
                                }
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

#[derive(Debug)]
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

// A resolved writable target in the VM's reference-cell environment. Replaying an
// index expression to write a result back could dispatch a child tool twice.
#[derive(Debug)]
enum Location {
    Var(String),
    ObjectProp { obj: JsObject, key: String },
    ArrayElem { arr: JsArray, index: usize },
}

struct Vm<'a> {
    host: &'a dyn PtcHostBridge,
    env: Rc<EnvFrame>,
    steps: usize,
    depth: usize,
    eval_depth: usize,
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
    regex_cache_order: VecDeque<((String, String), usize)>,
    regex_cache_bytes: usize,
    tracked_envs: Vec<Weak<EnvFrame>>,
    tracked_arrays: Vec<Weak<RefCell<Vec<JsValue>>>>,
    tracked_objects: Vec<Weak<RefCell<BTreeMap<String, JsValue>>>>,
}

impl Drop for Vm<'_> {
    fn drop(&mut self) {
        // Break any Rc reference cycles (e.g. recursive functions capturing
        // their defining EnvFrame, or self-referential arrays/objects) before
        // Vm fields drop. Iterative Drop guarantees O(1) Rust stack usage.
        let mut garbage: Vec<JsValue> = Vec::new();
        for weak in self.tracked_envs.drain(..) {
            if let Some(env) = weak.upgrade() {
                if let Ok(mut bindings) = env.bindings.try_borrow_mut() {
                    garbage.extend(bindings.drain().map(|(_, v)| v));
                }
                if let Ok(mut parent) = env.parent.try_borrow_mut() {
                    let _ = parent.take();
                }
            }
        }
        for weak in self.tracked_arrays.drain(..) {
            if let Some(arr) = weak.upgrade() {
                if let Ok(mut items) = arr.try_borrow_mut() {
                    garbage.extend(items.drain(..));
                }
            }
        }
        for weak in self.tracked_objects.drain(..) {
            if let Some(obj) = weak.upgrade() {
                if let Ok(mut map) = obj.try_borrow_mut() {
                    garbage.extend(std::mem::take(&mut *map).into_values());
                }
            }
        }
        drop(garbage);
    }
}

impl<'a> Vm<'a> {
    fn new(host: &'a dyn PtcHostBridge) -> Self {
        let root_env = Rc::new(EnvFrame::new(None));
        let tracked_envs = vec![Rc::downgrade(&root_env)];
        Self {
            host,
            env: root_env,
            steps: 0,
            depth: 0,
            eval_depth: 0,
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
            regex_cache_order: VecDeque::new(),
            regex_cache_bytes: 0,
            tracked_envs,
            tracked_arrays: Vec::new(),
            tracked_objects: Vec::new(),
        }
    }

    fn new_array(&mut self, items: Vec<JsValue>) -> JsValue {
        let arr = JsArray::new(items);
        self.tracked_arrays.push(arr.downgrade());
        JsValue::Array(arr)
    }

    fn new_object_raw(&mut self, map: BTreeMap<String, JsValue>) -> JsObject {
        let obj = JsObject::new(map);
        self.tracked_objects.push(obj.downgrade());
        obj
    }

    fn new_object(&mut self, map: BTreeMap<String, JsValue>) -> JsValue {
        JsValue::Object(self.new_object_raw(map))
    }

    #[allow(clippy::wrong_self_convention)]
    fn from_serde(&mut self, v: &Value) -> EvalResult<JsValue> {
        from_serde_tracked(v, &mut self.tracked_arrays, &mut self.tracked_objects)
            .map_err(EvalSignal::Fatal)
    }

    #[allow(clippy::wrong_self_convention)]
    fn from_serde_throw(&mut self, v: &Value) -> EvalResult<JsValue> {
        from_serde_tracked(v, &mut self.tracked_arrays, &mut self.tracked_objects)
            .map_err(|e| EvalSignal::Throw(JsValue::String(e)))
    }

    #[allow(clippy::wrong_self_convention)]
    fn from_exact_json_owned(&mut self, v: ExactJson) -> Result<JsValue, String> {
        from_exact_json_tracked(v, &mut self.tracked_arrays, &mut self.tracked_objects)
    }

    fn push_scope(&mut self) -> Rc<EnvFrame> {
        let prev = Rc::clone(&self.env);
        let child = Rc::new(EnvFrame::new(Some(Rc::clone(&self.env))));
        self.tracked_envs.push(Rc::downgrade(&child));
        self.env = child;
        prev
    }

    fn pop_scope(&mut self, prev: Rc<EnvFrame>) {
        self.env = prev;
    }

    fn guard_eval_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> EvalResult<T>) -> EvalResult<T> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(
                "PTC maximum evaluation depth exceeded".into(),
            ));
        }
        self.eval_depth += 1;
        let res = f(self);
        self.eval_depth -= 1;
        res
    }

    fn check_cancelled(&self) -> EvalResult<()> {
        if self.host.is_cancelled() {
            return Err(EvalSignal::Fatal(
                "Cancelled: PTC execution cancelled".into(),
            ));
        }
        Ok(())
    }

    fn tick(&mut self) -> EvalResult<()> {
        self.check_cancelled()?;
        self.charge_steps(1)
    }

    fn charge_steps(&mut self, count: usize) -> EvalResult<()> {
        self.check_cancelled()?;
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

    fn check_value_bytes_iter_with_active<'b>(
        &self,
        values: impl IntoIterator<Item = &'b JsValue>,
        op: &str,
        initial_active: Option<usize>,
    ) -> EvalResult<()> {
        let limit = self.max_value_bytes();
        let mut total = 0usize;
        for val in values {
            if !accumulate_bytes_with_active(val, limit, &mut total, initial_active) {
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
        self.append_js_string_with_root(val, out, op, None)
    }

    fn append_js_string_with_root(
        &mut self,
        val: &JsValue,
        out: &mut String,
        op: &str,
        initial_active: Option<usize>,
    ) -> EvalResult<()> {
        enum AppendStep {
            Value(JsValue),
            Comma,
            LeaveArray(usize),
        }
        match val {
            JsValue::String(s) => return self.push_bounded_str(out, s, op),
            JsValue::Array(_) => {}
            other => return self.push_bounded_str(out, &other.to_js_string(), op),
        }
        let mut stack = vec![AppendStep::Value(val.clone())];
        let mut active_arrays: HashSet<usize> = HashSet::new();
        if let Some(root_ptr) = initial_active {
            active_arrays.insert(root_ptr);
        }
        let mut array_depth = 0usize;
        while let Some(step) = stack.pop() {
            match step {
                AppendStep::Comma => {
                    self.push_bounded_str(out, ",", op)?;
                }
                AppendStep::LeaveArray(ptr) => {
                    active_arrays.remove(&ptr);
                    array_depth = array_depth.saturating_sub(1);
                }
                AppendStep::Value(cur) => match cur {
                    JsValue::String(s) => {
                        self.push_bounded_str(out, &s, op)?;
                    }
                    JsValue::Array(arr) => {
                        let ptr = arr.ptr_id();
                        if !active_arrays.insert(ptr) {
                            continue;
                        }
                        if array_depth >= PTC_MAX_CALL_DEPTH {
                            return Err(EvalSignal::Throw(JsValue::String(format!(
                                "RangeError: {op} exceeds PTC sandbox nesting depth ({PTC_MAX_CALL_DEPTH})"
                            ))));
                        }
                        array_depth += 1;
                        let snapshot = arr.borrow().clone();
                        let sep_total = snapshot.len().saturating_sub(1);
                        let next = out
                            .len()
                            .checked_add(sep_total)
                            .ok_or_else(|| self.range_error(op))?;
                        self.check_byte_ceiling(next, op)?;
                        stack.push(AppendStep::LeaveArray(ptr));
                        for (i, item) in snapshot.into_iter().enumerate().rev() {
                            self.tick()?;
                            stack.push(AppendStep::Value(item));
                            if i > 0 {
                                stack.push(AppendStep::Comma);
                            }
                        }
                    }
                    other => {
                        self.push_bounded_str(out, &other.to_js_string(), op)?;
                    }
                },
            }
        }
        Ok(())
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
        let slot_overhead = PTC_MAX_RESULT_BYTES / PTC_MAX_CALL_DEPTH;
        let entry_bytes = key
            .0
            .len()
            .saturating_add(key.1.len())
            .saturating_add(slot_overhead);
        if entry_bytes <= PTC_MAX_RESULT_BYTES {
            while self.regex_cache.len() >= PTC_MAX_CALL_DEPTH
                || self.regex_cache_bytes.saturating_add(entry_bytes) > PTC_MAX_RESULT_BYTES
            {
                let Some((oldest_key, oldest_bytes)) = self.regex_cache_order.pop_front() else {
                    break;
                };
                if self.regex_cache.remove(&oldest_key).is_some() {
                    self.regex_cache_bytes = self.regex_cache_bytes.saturating_sub(oldest_bytes);
                }
            }
            self.regex_cache.insert(key.clone(), re.clone());
            self.regex_cache_order.push_back((key, entry_bytes));
            self.regex_cache_bytes = self.regex_cache_bytes.saturating_add(entry_bytes);
        }
        Ok(re)
    }

    fn define(&mut self, name: String, value: JsValue) {
        self.env.bindings.borrow_mut().insert(name, value);
    }

    fn lookup(&self, name: &str) -> JsValue {
        let mut cur = Some(Rc::clone(&self.env));
        while let Some(frame) = cur {
            if let Some(val) = frame.bindings.borrow().get(name) {
                return val.clone();
            }
            cur = frame.parent.borrow().clone();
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
        let mut cur = Some(Rc::clone(&self.env));
        while let Some(frame) = cur {
            let exists = frame.bindings.borrow().contains_key(name);
            if exists {
                frame.bindings.borrow_mut().insert(name.to_owned(), value);
                return;
            }
            cur = frame.parent.borrow().clone();
        }
        self.define(name.to_owned(), value);
    }

    fn bind_pattern(&mut self, pat: &Pattern, value: JsValue) -> EvalResult<()> {
        match pat {
            Pattern::Ident(name) => {
                self.define(name.clone(), value);
                Ok(())
            }
            Pattern::Array(elems) => self.guard_eval_depth(|vm| {
                let items: Vec<JsValue> = match value {
                    JsValue::Array(a) => a.borrow().clone(),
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
                                    val = vm.eval_expr(def_expr)?;
                                }
                            }
                            vm.bind_pattern(pattern, val)?;
                            idx += 1;
                        }
                        ArrayPatternElem::Rest(rest_pat) => {
                            let rest = items.get(idx..).unwrap_or(&[]).to_vec();
                            let rest_arr = vm.new_array(rest);
                            vm.bind_pattern(rest_pat, rest_arr)?;
                            break;
                        }
                    }
                }
                Ok(())
            }),
            Pattern::Object(elems) => self.guard_eval_depth(|vm| {
                let map = match value {
                    JsValue::Object(m) => m.borrow().clone(),
                    _ => BTreeMap::new(),
                };
                let mut excluded = HashSet::new();
                for elem in elems {
                    match elem {
                        ObjectPatternElem::Prop {
                            key,
                            pattern,
                            default,
                        } => {
                            let prop_key = match key {
                                ObjectPatternKey::Static(k) => k.clone(),
                                ObjectPatternKey::Computed(e) => vm.eval_expr(e)?.to_js_string(),
                            };
                            let mut val = map.get(&prop_key).cloned().unwrap_or(JsValue::Undefined);
                            excluded.insert(prop_key);
                            if matches!(val, JsValue::Undefined) {
                                if let Some(def_expr) = default {
                                    val = vm.eval_expr(def_expr)?;
                                }
                            }
                            vm.bind_pattern(pattern, val)?;
                        }
                        ObjectPatternElem::Rest(rest_name) => {
                            let mut rest_map = BTreeMap::new();
                            let limit = vm.max_value_bytes();
                            let mut total = 0usize;
                            for (k, v) in &map {
                                if excluded.contains(k) {
                                    continue;
                                }
                                vm.tick()?;
                                if !check_object_entry_with_active(
                                    &rest_map, k, v, &mut total, limit, None,
                                ) {
                                    return Err(vm.range_error("Object rest destructuring"));
                                }
                                rest_map.insert(k.clone(), v.clone());
                            }
                            let rest_obj = vm.new_object(rest_map);
                            vm.define(rest_name.clone(), rest_obj);
                            break;
                        }
                    }
                }
                Ok(())
            }),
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
                // Capture the live lexical EnvFrame reference before inserting `name`
                // so recursive and mutually recursive functions resolve themselves cleanly.
                let func = JsValue::Function(Rc::new(JsFunc {
                    params: params.clone(),
                    body: body.clone(),
                    env: RefCell::new(Some(Rc::clone(&self.env))),
                }));
                self.define(name.clone(), func);
                Ok(())
            }
            Stmt::Block(stmts) => self.exec_block_stmt(stmts),
            Stmt::If { .. } => self.exec_if_chain(stmt),
            Stmt::While { cond, body } => self.exec_while_stmt(cond, body),
            Stmt::ForClassic {
                init,
                cond,
                update,
                body,
            } => self.exec_for_classic_stmt(init.as_deref(), cond.as_ref(), update.as_ref(), body),
            Stmt::ForOf {
                pattern,
                iter,
                body,
                is_in,
            } => self.exec_for_of_stmt(pattern, iter, body, *is_in),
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
            } => self.exec_try_catch_stmt(
                try_body,
                catch_param.as_deref(),
                catch_body.as_deref(),
                finally_body.as_deref(),
            ),
            Stmt::Expr(expr) => {
                self.eval_expr(expr)?;
                Ok(())
            }
        }
    }

    #[inline(never)]
    fn exec_block_stmt(&mut self, stmts: &[Stmt]) -> EvalResult<()> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += 1;
        let prev = self.push_scope();
        let res = self.exec_stmts(stmts);
        self.pop_scope(prev);
        self.eval_depth -= 1;
        res
    }

    #[inline(never)]
    fn exec_if_chain(&mut self, mut cur: &Stmt) -> EvalResult<()> {
        let mut local_depth = 0usize;
        while let Stmt::If {
            cond,
            then_br,
            else_br,
        } = cur
        {
            if self.eval_depth + local_depth >= PTC_MAX_CALL_DEPTH {
                return Err(EvalSignal::Fatal(format!(
                    "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
                )));
            }
            self.eval_depth += local_depth + 1;
            let cond_res = self.eval_expr(cond);
            self.eval_depth -= local_depth + 1;
            if cond_res?.is_truthy() {
                local_depth += 1;
                cur = then_br;
            } else if let Some(eb) = else_br {
                local_depth += 1;
                cur = eb;
            } else {
                return Ok(());
            }
        }
        if self.eval_depth + local_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += local_depth;
        let res = self.exec_stmt(cur);
        self.eval_depth -= local_depth;
        res
    }

    #[inline(never)]
    fn exec_while_stmt(&mut self, cond: &Expr, body: &Stmt) -> EvalResult<()> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += 1;
        let res = (|| -> EvalResult<()> {
            while self.eval_expr(cond)?.is_truthy() {
                self.tick()?;
                match self.exec_stmt(body) {
                    Ok(()) | Err(EvalSignal::Continue) => {}
                    Err(EvalSignal::Break) => break,
                    Err(sig) => return Err(sig),
                }
            }
            Ok(())
        })();
        self.eval_depth -= 1;
        res
    }

    #[inline(never)]
    fn exec_for_classic_stmt(
        &mut self,
        init: Option<&Stmt>,
        cond: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
    ) -> EvalResult<()> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += 1;
        let prev = self.push_scope();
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
        self.pop_scope(prev);
        self.eval_depth -= 1;
        res
    }

    #[inline(never)]
    fn exec_for_of_stmt(
        &mut self,
        pattern: &Pattern,
        iter: &Expr,
        body: &Stmt,
        is_in: bool,
    ) -> EvalResult<()> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += 1;
        let res = (|| -> EvalResult<()> {
            let collection = self.eval_expr(iter)?;
            if !is_in {
                if let JsValue::String(s) = collection {
                    for ch in s.chars() {
                        self.tick()?;
                        let prev = self.push_scope();
                        let r = self
                            .bind_pattern(pattern, JsValue::String(ch.to_string()))
                            .and_then(|()| self.exec_stmt(body));
                        self.pop_scope(prev);
                        match r {
                            Ok(()) | Err(EvalSignal::Continue) => {}
                            Err(EvalSignal::Break) => break,
                            Err(sig) => return Err(sig),
                        }
                    }
                    return Ok(());
                }
            }
            let elements: Vec<JsValue> = if is_in {
                match collection {
                    JsValue::Object(m) => m.borrow().keys().cloned().map(JsValue::String).collect(),
                    JsValue::Array(a) => (0..a.borrow().len())
                        .map(|i| JsValue::String(i.to_string()))
                        .collect(),
                    _ => Vec::new(),
                }
            } else {
                match collection {
                    JsValue::Array(a) => a.borrow().clone(),
                    JsValue::Set(set) => set.values(),
                    _ => Vec::new(),
                }
            };
            for item in elements {
                self.tick()?;
                let prev = self.push_scope();
                let r = self
                    .bind_pattern(pattern, item)
                    .and_then(|()| self.exec_stmt(body));
                self.pop_scope(prev);
                match r {
                    Ok(()) | Err(EvalSignal::Continue) => {}
                    Err(EvalSignal::Break) => break,
                    Err(sig) => return Err(sig),
                }
            }
            Ok(())
        })();
        self.eval_depth -= 1;
        res
    }

    #[inline(never)]
    fn exec_try_catch_stmt(
        &mut self,
        try_body: &[Stmt],
        catch_param: Option<&str>,
        catch_body: Option<&[Stmt]>,
        finally_body: Option<&[Stmt]>,
    ) -> EvalResult<()> {
        if self.eval_depth >= PTC_MAX_CALL_DEPTH {
            return Err(EvalSignal::Fatal(format!(
                "PTC sandbox maximum evaluation depth exceeded ({PTC_MAX_CALL_DEPTH})"
            )));
        }
        self.eval_depth += 1;
        let res = (|| -> EvalResult<()> {
            let mut outcome = {
                let prev = self.push_scope();
                let r = self.exec_stmts(try_body);
                self.pop_scope(prev);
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
                    let prev = self.push_scope();
                    if let Some(p) = catch_param {
                        self.define(p.to_owned(), err_val);
                    }
                    outcome = self.exec_stmts(cb);
                    self.pop_scope(prev);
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
                let prev = self.push_scope();
                let f_res = self.exec_stmts(fb);
                self.pop_scope(prev);
                f_res?;
            }
            outcome
        })();
        self.eval_depth -= 1;
        res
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
            Expr::Regex(p, f) => Ok(JsValue::Regex(p.clone(), f.clone())),
            Expr::Ident(name) => {
                Self::check_global(name)?;
                Ok(self.lookup(name))
            }
            Expr::Arrow { name, params, body } => {
                if let Some(fn_name) = name {
                    let cell = Rc::new(EnvFrame::new(Some(Rc::clone(&self.env))));
                    self.tracked_envs.push(Rc::downgrade(&cell));
                    let func = JsValue::Function(Rc::new(JsFunc {
                        params: params.clone(),
                        body: body.clone(),
                        env: RefCell::new(Some(Rc::clone(&cell))),
                    }));
                    cell.bindings
                        .borrow_mut()
                        .insert(fn_name.clone(), func.clone());
                    return Ok(func);
                }
                Ok(JsValue::Function(Rc::new(JsFunc {
                    params: params.clone(),
                    body: body.clone(),
                    env: RefCell::new(Some(Rc::clone(&self.env))),
                })))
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
                            let args = self.guard_eval_depth(|vm| vm.eval_arguments(args))?;
                            let max_bytes = self.max_value_bytes();
                            return builtins::construct(kind, args, max_bytes, &mut || self.tick());
                        }
                        JsValue::HostObject("Promise") => {
                            let args = self.guard_eval_depth(|vm| vm.eval_arguments(args))?;
                            return self.construct_promise(args);
                        }
                        _ => {}
                    }
                }
                self.eval_call(callee, args, *optional)
            }
            compound => self.guard_eval_depth(|vm| vm.eval_compound_expr(compound)),
        }
    }

    fn eval_compound_expr(&mut self, expr: &Expr) -> EvalResult<JsValue> {
        match expr {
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
                let strings = self.new_array(cooked.iter().cloned().map(JsValue::String).collect());
                let mut call_args = Vec::with_capacity(subs.len() + 1);
                call_args.push(strings);
                call_args.extend(subs);
                self.call_callable(&tag_val, call_args)
            }
            Expr::Array(items) => {
                let evaluated = self.eval_items(items, true)?;
                Ok(self.new_array(evaluated))
            }
            Expr::Object(items) => {
                let mut map = BTreeMap::new();
                let limit = self.max_value_bytes();
                let mut total = 0usize;
                for item in items {
                    match item {
                        ObjectItem::Prop(k, e) => {
                            let v = self.eval_expr(e)?;
                            if !check_object_entry_with_active(&map, k, &v, &mut total, limit, None)
                            {
                                return Err(self.range_error("Object literal"));
                            }
                            map.insert(k.clone(), v);
                        }
                        ObjectItem::ComputedProp(ke, ve) => {
                            let k = self.eval_expr(ke)?.to_js_string();
                            let v = self.eval_expr(ve)?;
                            if !check_object_entry_with_active(
                                &map, &k, &v, &mut total, limit, None,
                            ) {
                                return Err(self.range_error("Object literal"));
                            }
                            map.insert(k, v);
                        }
                        ObjectItem::Spread(e) => {
                            if let JsValue::Object(src) = self.eval_expr(e)? {
                                let entries: Vec<(String, JsValue)> = src
                                    .borrow()
                                    .iter()
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect();
                                for (k, v) in entries {
                                    self.tick()?;
                                    if !check_object_entry_with_active(
                                        &map, &k, &v, &mut total, limit, None,
                                    ) {
                                        return Err(self.range_error("Object spread"));
                                    }
                                    map.insert(k, v);
                                }
                            }
                        }
                    }
                }
                Ok(self.new_object(map))
            }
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
            Expr::Binary { .. } => self.eval_binary_expr(expr),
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
            _ => Ok(JsValue::Undefined),
        }
    }

    fn eval_binary_expr(&mut self, expr: &Expr) -> EvalResult<JsValue> {
        let mut chain: Vec<(BinOp, &Expr)> = Vec::new();
        let mut cur = expr;
        while let Expr::Binary { op, left, right } = cur {
            if chain.len() >= PTC_MAX_CALL_DEPTH {
                return Err(EvalSignal::Fatal(
                    "PTC maximum evaluation depth exceeded".into(),
                ));
            }
            chain.push((*op, right.as_ref()));
            cur = left.as_ref();
        }
        let mut acc = self.eval_expr(cur)?;
        let total_ops = chain.len();
        for (idx, (op, right_e)) in chain.into_iter().rev().enumerate() {
            if idx + 1 < total_ops {
                self.tick()?;
            }
            match op {
                BinOp::And => {
                    if acc.is_truthy() {
                        acc = self.eval_expr(right_e)?;
                    }
                }
                BinOp::Or => {
                    if !acc.is_truthy() {
                        acc = self.eval_expr(right_e)?;
                    }
                }
                BinOp::Nullish => {
                    if matches!(acc, JsValue::Null | JsValue::Undefined) {
                        acc = self.eval_expr(right_e)?;
                    }
                }
                eager_op => {
                    let r = self.eval_expr(right_e)?;
                    acc = self.apply_binary(eager_op, acc, r)?;
                }
            }
        }
        Ok(acc)
    }

    fn apply_binary(&mut self, op: BinOp, l: JsValue, r: JsValue) -> EvalResult<JsValue> {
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
                    JsValue::Object(m) => m.borrow().contains_key(&key),
                    JsValue::Array(a) => key.parse::<usize>().is_ok_and(|i| i < a.borrow().len()),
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
        enum LocStep<'b> {
            Member { prop: &'b str, optional: bool },
            Index { index: &'b Expr, optional: bool },
        }
        let mut steps: Vec<LocStep<'_>> = Vec::new();
        let mut cur = expr;
        loop {
            match cur {
                Expr::Member {
                    object,
                    prop,
                    optional,
                } => {
                    self.tick()?;
                    if steps.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(EvalSignal::Fatal(
                            "PTC maximum evaluation depth exceeded".into(),
                        ));
                    }
                    steps.push(LocStep::Member {
                        prop,
                        optional: *optional,
                    });
                    cur = object;
                }
                Expr::Index {
                    object,
                    index,
                    optional,
                } => {
                    self.tick()?;
                    if steps.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(EvalSignal::Fatal(
                            "PTC maximum evaluation depth exceeded".into(),
                        ));
                    }
                    steps.push(LocStep::Index {
                        index,
                        optional: *optional,
                    });
                    cur = object;
                }
                _ => break,
            }
        }
        let (mut val, mut loc) = match cur {
            Expr::Ident(name) => (self.eval_expr(cur)?, Some(Location::Var(name.clone()))),
            Expr::Assign { target, op, value } => {
                self.tick()?;
                self.guard_eval_depth(|vm| vm.eval_assign(target, *op, value))?
            }
            _ => (self.eval_expr(cur)?, None),
        };
        for step in steps.into_iter().rev() {
            match step {
                LocStep::Member { prop, optional } => {
                    if optional && matches!(val, JsValue::Null | JsValue::Undefined) {
                        val = JsValue::Undefined;
                        loc = None;
                        continue;
                    }
                    let next_val = self.get_prop(&val, prop);
                    loc = match &val {
                        JsValue::Object(obj) => Some(Location::ObjectProp {
                            obj: obj.clone(),
                            key: prop.to_owned(),
                        }),
                        JsValue::Array(arr) => Self::index(prop)
                            .filter(|&i| i <= arr.borrow().len())
                            .map(|index| Location::ArrayElem {
                                arr: arr.clone(),
                                index,
                            }),
                        _ => None,
                    };
                    val = next_val;
                }
                LocStep::Index { index, optional } => {
                    if optional && matches!(val, JsValue::Null | JsValue::Undefined) {
                        val = JsValue::Undefined;
                        loc = None;
                        continue;
                    }
                    let key = self.eval_expr(index)?.to_js_string();
                    let next_val = self.get_prop(&val, &key);
                    loc = match &val {
                        JsValue::Object(obj) => Some(Location::ObjectProp {
                            obj: obj.clone(),
                            key,
                        }),
                        JsValue::Array(arr) => Self::index(&key)
                            .filter(|&i| i <= arr.borrow().len())
                            .map(|index| Location::ArrayElem {
                                arr: arr.clone(),
                                index,
                            }),
                        _ => None,
                    };
                    val = next_val;
                }
            }
        }
        Ok((val, loc))
    }

    fn write_location(&mut self, loc: &Location, value: JsValue) -> EvalResult<()> {
        match loc {
            Location::Var(name) => {
                self.assign_var(name, value);
                Ok(())
            }
            Location::ObjectProp { obj, key } => {
                let limit = self.max_value_bytes();
                let owner_ptr = obj.ptr_id();
                let key_size = std::mem::size_of::<String>();
                {
                    let map = obj.borrow();
                    let Some(mut existing) =
                        object_map_bytes_with_active(&map, Some(key), limit, Some(owner_ptr))
                    else {
                        return Err(self.range_error("Property assignment"));
                    };
                    if !value_ops::add_within(&mut existing, key_size, limit)
                        || !value_ops::add_within(&mut existing, key.len(), limit)
                        || !accumulate_bytes_with_active(
                            &value,
                            limit,
                            &mut existing,
                            Some(owner_ptr),
                        )
                    {
                        return Err(self.range_error("Property assignment"));
                    }
                }
                obj.borrow_mut().insert(key.clone(), value);
                Ok(())
            }
            Location::ArrayElem { arr, index } => {
                let limit = self.max_value_bytes();
                let owner_ptr = arr.ptr_id();
                {
                    let vec = arr.borrow();
                    if *index > vec.len() {
                        return Err(Self::invalid_target());
                    }
                    if !check_array_assign_bytes(&vec, *index, &value, limit, owner_ptr) {
                        return Err(self.range_error("Array assignment"));
                    }
                }
                let mut vec = arr.borrow_mut();
                if *index > vec.len() {
                    return Err(Self::invalid_target());
                }
                if *index == vec.len() {
                    vec.push(value);
                } else {
                    vec[*index] = value;
                }
                Ok(())
            }
        }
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
            JsValue::Object(m) => m.borrow().get(prop).cloned().unwrap_or(JsValue::Undefined),
            JsValue::Regex(pat, flags) => match prop {
                "source" => JsValue::String(pat.clone()),
                "flags" => JsValue::String(flags.clone()),
                "global" => JsValue::Bool(flags.contains('g')),
                "ignoreCase" => JsValue::Bool(flags.contains('i')),
                "multiline" => JsValue::Bool(flags.contains('m')),
                _ => JsValue::Undefined,
            },
            JsValue::Set(set) if prop == "size" => JsValue::Number(set.len() as f64),
            JsValue::Array(a) if prop == "length" => JsValue::Number(a.borrow().len() as f64),
            JsValue::String(s) if prop == "length" => JsValue::Number(s.chars().count() as f64),
            JsValue::Array(a) => Self::index(prop)
                .and_then(|i| a.borrow().get(i).cloned())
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
        self.check_cancelled()?;
        if self.child_calls_count.load(Ordering::SeqCst) >= PTC_MAX_CHILD_CALLS {
            return Err(EvalSignal::Fatal(format!(
                "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
            )));
        }
        let idx = self.child_calls_count.fetch_add(1, Ordering::SeqCst);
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
            PendingMode::Call => (self.from_serde(&receipt), raw_source_signal(output)),
            PendingMode::Invoke if outcome.is_error => (
                Err(EvalSignal::Fatal(format!(
                    "Child tool '{}' failed: {}",
                    outcome.name, output
                ))),
                raw_source_signal(output),
            ),
            PendingMode::Invoke => match self.decode_tool_output_with_signal(output) {
                Ok((value, signal)) => (Ok(value), signal),
                Err(err) => (Err(err), raw_source_signal(output)),
            },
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

    fn unwrap_settled_promise(mut val: JsValue) -> EvalResult<Result<JsValue, JsValue>> {
        let mut depth = 0usize;
        while let JsValue::Promise(promise) = val {
            depth += 1;
            if depth > PTC_MAX_CALL_DEPTH {
                return Err(EvalSignal::Fatal(
                    "PTC maximum promise nesting depth exceeded".into(),
                ));
            }
            match promise.into_state() {
                PromiseState::Fulfilled(inner) => val = inner,
                PromiseState::Rejected(reason) => return Ok(Err(reason)),
            }
        }
        Ok(Ok(val))
    }

    fn resolve_pending(&mut self, val: JsValue) -> EvalResult<JsValue> {
        match Self::unwrap_settled_promise(val)? {
            Ok(JsValue::PendingCall { name, args, mode }) => {
                self.execute_one_child(&name, &args, mode)
            }
            Ok(JsValue::PendingSearch(args)) => self.run_catalog_search(&args),
            Ok(other) => Ok(other),
            Err(reason) => Err(EvalSignal::Throw(reason)),
        }
    }

    fn run_catalog_search(&mut self, args: &Value) -> EvalResult<JsValue> {
        self.check_cancelled()?;
        if self.catalog_searches >= PTC_MAX_CATALOG_SEARCHES {
            return Err(EvalSignal::Fatal(format!(
                "PTC catalog.search limit exceeded (max {PTC_MAX_CATALOG_SEARCHES})"
            )));
        }
        self.catalog_searches += 1;
        let res = self.host.search_catalog(args);
        self.host.on_catalog_search(args, &res);
        self.from_serde(&res)
    }

    fn resolve_promise_all(&mut self, items: Vec<JsValue>) -> EvalResult<JsValue> {
        // Inspect every item for synchronous rejections and unwrap nested
        // Promise.resolve(PendingCall/PendingSearch) BEFORE advancing
        // child_calls_count or stage telemetry.
        let mut unwrapped: Vec<JsValue> = Vec::with_capacity(items.len());
        let mut all_parallelizable = true;
        let mut pending_count = 0usize;
        for item in items {
            match Self::unwrap_settled_promise(item)? {
                Ok(val) => {
                    match &val {
                        JsValue::PendingCall { name, .. } => {
                            pending_count += 1;
                            if !self.host.is_read_only(name) {
                                all_parallelizable = false;
                            }
                        }
                        JsValue::PendingSearch(_) => {
                            all_parallelizable = false;
                        }
                        _ => {}
                    }
                    unwrapped.push(val);
                }
                Err(reason) => return Err(EvalSignal::Throw(reason)),
            }
        }

        if all_parallelizable && pending_count > 1 {
            self.check_cancelled()?;
            if self
                .child_calls_count
                .load(Ordering::SeqCst)
                .saturating_add(pending_count)
                > PTC_MAX_CHILD_CALLS
            {
                return Err(EvalSignal::Fatal(format!(
                    "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
                )));
            }
            let base_idx = self
                .child_calls_count
                .fetch_add(pending_count, Ordering::SeqCst);
            self.call_stages += 1;
            self.parallel_stages += 1;
            let mut slots: Vec<Option<JsValue>> = vec![None; unwrapped.len()];
            let mut work: Vec<(usize, String, Value, PendingMode, usize)> = Vec::new();
            let mut seq = 0usize;
            for (pos, item) in unwrapped.into_iter().enumerate() {
                match item {
                    JsValue::PendingCall { name, args, mode } => {
                        work.push((pos, name, args, mode, base_idx + seq));
                        seq += 1;
                    }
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
            let resolved: Vec<JsValue> = slots
                .into_iter()
                .map(|s| s.unwrap_or(JsValue::Undefined))
                .collect();
            return Ok(self.new_array(resolved));
        }

        // Sequential fallback (mutating tools or mixed promises).
        let mut out = Vec::with_capacity(unwrapped.len());
        for item in unwrapped {
            out.push(self.resolve_pending(item)?);
        }
        Ok(self.new_array(out))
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
        let state = JsPromiseSettler::new();
        let resolve = JsValue::PromiseSettler {
            state: state.clone(),
            kind: PromiseSettlerKind::Resolve,
        };
        let reject = JsValue::PromiseSettler {
            state: state.clone(),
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
        Ok(JsValue::Promise(JsPromise::new(settled)))
    }

    fn make_settled_fulfilled(&mut self, value: JsValue) -> JsValue {
        let mut m = BTreeMap::new();
        m.insert("status".into(), JsValue::String("fulfilled".into()));
        m.insert("value".into(), value);
        self.new_object(m)
    }

    fn make_settled_rejected(&mut self, reason: JsValue) -> JsValue {
        let mut m = BTreeMap::new();
        m.insert("status".into(), JsValue::String("rejected".into()));
        m.insert("reason".into(), reason);
        self.new_object(m)
    }

    fn resolve_promise_all_settled(&mut self, items: Vec<JsValue>) -> EvalResult<JsValue> {
        let mut unwrapped: Vec<Result<JsValue, JsValue>> = Vec::with_capacity(items.len());
        let mut all_parallelizable = true;
        let mut pending_count = 0usize;
        for item in items {
            let entry = Self::unwrap_settled_promise(item)?;
            if let Ok(val) = &entry {
                match val {
                    JsValue::PendingCall { name, .. } => {
                        pending_count += 1;
                        if !self.host.is_read_only(name) {
                            all_parallelizable = false;
                        }
                    }
                    JsValue::PendingSearch(_) => {
                        all_parallelizable = false;
                    }
                    _ => {}
                }
            }
            unwrapped.push(entry);
        }

        if all_parallelizable && pending_count > 1 {
            self.check_cancelled()?;
            if self
                .child_calls_count
                .load(Ordering::SeqCst)
                .saturating_add(pending_count)
                > PTC_MAX_CHILD_CALLS
            {
                return Err(EvalSignal::Fatal(format!(
                    "PTC child call limit exceeded (max {PTC_MAX_CHILD_CALLS} calls per program)"
                )));
            }
            let base_idx = self
                .child_calls_count
                .fetch_add(pending_count, Ordering::SeqCst);
            self.call_stages += 1;
            self.parallel_stages += 1;
            let mut slots: Vec<Option<JsValue>> = vec![None; unwrapped.len()];
            let mut work: Vec<(usize, String, Value, PendingMode, usize)> = Vec::new();
            let mut seq = 0usize;
            for (pos, entry) in unwrapped.into_iter().enumerate() {
                match entry {
                    Ok(JsValue::PendingCall { name, args, mode }) => {
                        work.push((pos, name, args, mode, base_idx + seq));
                        seq += 1;
                    }
                    Ok(other) => slots[pos] = Some(self.make_settled_fulfilled(other)),
                    Err(reason) => slots[pos] = Some(self.make_settled_rejected(reason)),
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
                    Ok(value) => slots[pos] = Some(self.make_settled_fulfilled(value)),
                    Err(EvalSignal::Throw(reason)) => {
                        slots[pos] = Some(self.make_settled_rejected(reason));
                    }
                    Err(fatal) => {
                        first_fatal.get_or_insert(fatal);
                    }
                }
            }
            if let Some(fatal) = first_fatal {
                return Err(fatal);
            }
            let settled: Vec<JsValue> = slots
                .into_iter()
                .map(|s| s.unwrap_or(JsValue::Undefined))
                .collect();
            return Ok(self.new_array(settled));
        }

        let mut out = Vec::with_capacity(unwrapped.len());
        for entry in unwrapped {
            self.tick()?;
            match entry {
                Ok(item) => match self.resolve_pending(item) {
                    Ok(v) => out.push(self.make_settled_fulfilled(v)),
                    Err(EvalSignal::Throw(reason)) => out.push(self.make_settled_rejected(reason)),
                    Err(sig) => return Err(sig),
                },
                Err(reason) => out.push(self.make_settled_rejected(reason)),
            }
        }
        Ok(self.new_array(out))
    }

    fn eval_string_raw(&mut self, args: Vec<JsValue>) -> EvalResult<JsValue> {
        let Some(template) = args.first() else {
            return Err(EvalSignal::Throw(JsValue::String(
                "TypeError: Cannot convert undefined or null to object".into(),
            )));
        };
        let raw_val = match template {
            JsValue::Object(m) => m.borrow().get("raw").cloned().unwrap_or(JsValue::Undefined),
            JsValue::Array(_) => template.clone(),
            _ => {
                return Err(EvalSignal::Throw(JsValue::String(
                    "TypeError: String.raw requires an object with a raw property".into(),
                )));
            }
        };
        let raw_chunks: Vec<String> = match raw_val {
            JsValue::Array(arr) => {
                let items = arr.borrow().clone();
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
                            JsValue::Promise(inner) => inner.into_state(),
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
        let Some(captured_env) = func.env.borrow().clone() else {
            return Err(EvalSignal::Fatal(
                "PTC function environment unavailable".into(),
            ));
        };
        self.depth += 1;
        let saved_env = std::mem::replace(&mut self.env, captured_env);
        let _frame_prev = self.push_scope();
        let res = (|| {
            let mut args = args.into_iter();
            for param in &func.params {
                if param.rest {
                    let rest_vals: Vec<JsValue> = args.by_ref().collect();
                    let rest_arr = self.new_array(rest_vals);
                    self.bind_pattern(&param.pattern, rest_arr)?;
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
        self.env = saved_env;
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
                JsValue::Array(a) => {
                    let snapshot = a.borrow().clone();
                    snapshot.into_iter().try_for_each(push)?;
                }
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
            let recv = self.guard_eval_depth(|vm| vm.eval_expr(object))?;
            if *optional && matches!(recv, JsValue::Null | JsValue::Undefined) {
                return Ok(JsValue::Undefined);
            }
            // If `recv` is an ordinary object storing a closure (or nullish for `?.()`),
            // check before evaluating arguments so optional calls short-circuit cleanly.
            if let JsValue::Object(ref obj) = recv {
                let prop_val = obj.borrow().get(prop).cloned();
                match prop_val {
                    Some(JsValue::Function(f)) => {
                        let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
                        return self.call_user_fn(&f, args);
                    }
                    Some(
                        callable @ (JsValue::PromiseSettler { .. }
                        | JsValue::HostObject("String.raw")),
                    ) => {
                        let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
                        return self.call_callable(&callable, args);
                    }
                    None | Some(JsValue::Null | JsValue::Undefined) if optional_call => {
                        return Ok(JsValue::Undefined);
                    }
                    _ => {}
                }
            }
            let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
            return self.eval_method_call(recv, prop, args);
        }

        // Direct global / closure call (`fn(args)` or `fn?.(args)`)
        if let Expr::Ident(name) = callee {
            // Resolve the capability before evaluating effectful arguments.
            Self::check_global(name)?;
            const BUILTIN_GLOBAL_FNS: &[&str] = &[
                "String",
                "Number",
                "Boolean",
                "BigInt",
                "parseInt",
                "parseFloat",
                "isNaN",
                "isFinite",
                "Error",
                "RegExp",
            ];
            if !BUILTIN_GLOBAL_FNS.contains(&name.as_str()) {
                let val = self.lookup(name);
                if optional_call && matches!(val, JsValue::Null | JsValue::Undefined) {
                    return Ok(JsValue::Undefined);
                }
                let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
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
            let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
            return Ok(match name.as_str() {
                "String" => JsValue::String(match args.first() {
                    Some(v) => self.value_to_js_string(v, "String")?,
                    None => String::new(),
                }),
                "Number" => JsValue::Number(args.first().map(JsValue::to_number).unwrap_or(0.0)),
                "Boolean" => JsValue::Bool(args.first().is_some_and(JsValue::is_truthy)),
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
                    JsValue::BigInt(bi)
                }
                "parseInt" => {
                    let s = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    let radix = args.get(1).map_or(0.0, JsValue::to_number);
                    JsValue::Number(js_parse_int(&s, radix))
                }
                "parseFloat" => {
                    let s = args.first().map(JsValue::to_js_string).unwrap_or_default();
                    JsValue::Number(s.trim().parse::<f64>().unwrap_or(f64::NAN))
                }
                "isNaN" => JsValue::Bool(args.first().is_none_or(|v| v.to_number().is_nan())),
                "isFinite" => {
                    JsValue::Bool(args.first().is_some_and(|v| v.to_number().is_finite()))
                }
                "Error" => self.new_object(BTreeMap::from([(
                    "message".into(),
                    JsValue::String(args.first().map(JsValue::to_js_string).unwrap_or_default()),
                )])),
                "RegExp" => JsValue::Regex(
                    args.first().map(JsValue::to_js_string).unwrap_or_default(),
                    args.get(1).map(JsValue::to_js_string).unwrap_or_default(),
                ),
                _ => {
                    return Err(EvalSignal::Fatal(format!(
                        "TypeError: {name} is not a function"
                    )))
                }
            });
        }

        // Resolve a computed receiver and key once, before arguments. A host
        // namespace has no ordinary properties for get_index to look up.
        if let Expr::Index {
            object,
            index,
            optional,
        } = callee
        {
            self.tick()?;
            let (recv, key) = self.guard_eval_depth(|vm| {
                let recv = vm.eval_expr(object)?;
                if *optional && matches!(recv, JsValue::Null | JsValue::Undefined) {
                    return Ok((recv, None));
                }
                let key = vm.eval_expr(index)?;
                Ok((recv, Some(key)))
            })?;
            let Some(key) = key else {
                return Ok(JsValue::Undefined);
            };
            if matches!(recv, JsValue::HostObject("tools")) {
                let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
                return self.eval_tools_method(&key.to_js_string(), args);
            }
            let func_val = self.get_prop(&recv, &key.to_js_string());
            if optional_call && matches!(func_val, JsValue::Null | JsValue::Undefined) {
                return Ok(JsValue::Undefined);
            }
            let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
            return self.call_callable(&func_val, args);
        }

        let func_val = self.guard_eval_depth(|vm| vm.eval_expr(callee))?;
        if optional_call && matches!(func_val, JsValue::Null | JsValue::Undefined) {
            return Ok(JsValue::Undefined);
        }
        let args = self.guard_eval_depth(|vm| vm.eval_arguments(arg_exprs))?;
        self.call_callable(&func_val, args)
    }

    fn eval_method_call(
        &mut self,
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
            JsValue::Set(set) => set.method(method, args, self.max_value_bytes()),
            JsValue::HostObject("Promise") => match method {
                "all" => {
                    let items = match args.into_iter().next() {
                        None => Vec::new(),
                        Some(JsValue::Array(arr)) => arr.borrow().clone(),
                        _ => {
                            return Err(EvalSignal::Fatal("Promise.all requires an array".into()));
                        }
                    };
                    self.resolve_promise_all(items)
                }
                "allSettled" => {
                    let items = match args.into_iter().next() {
                        None => Vec::new(),
                        Some(JsValue::Array(arr)) => arr.borrow().clone(),
                        _ => {
                            return Err(EvalSignal::Fatal(
                                "Promise.allSettled requires an array".into(),
                            ));
                        }
                    };
                    self.resolve_promise_all_settled(items)
                }
                "race" => {
                    let items = match args.into_iter().next() {
                        None => Vec::new(),
                        Some(JsValue::Array(arr)) => arr.borrow().clone(),
                        _ => {
                            return Err(EvalSignal::Fatal("Promise.race requires an array".into()));
                        }
                    };
                    match items.into_iter().next() {
                        Some(first) => self.resolve_pending(first),
                        None => Err(EvalSignal::Fatal(
                            "Promise.race requires at least one item inside PTC sandbox".into(),
                        )),
                    }
                }
                "any" => {
                    let items = match args.into_iter().next() {
                        None => Vec::new(),
                        Some(JsValue::Array(arr)) => arr.borrow().clone(),
                        _ => {
                            return Err(EvalSignal::Fatal("Promise.any requires an array".into()));
                        }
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
                        other => Ok(JsValue::Promise(JsPromise::new(PromiseState::Fulfilled(
                            other,
                        )))),
                    }
                }
                "reject" => {
                    let reason = args.into_iter().next().unwrap_or(JsValue::Undefined);
                    Ok(JsValue::Promise(JsPromise::new(PromiseState::Rejected(
                        reason,
                    ))))
                }
                _ => Err(EvalSignal::Fatal(format!(
                    "Promise.{method} is not supported"
                ))),
            },
            JsValue::Promise(promise) => {
                let is_callable = |v: &JsValue| {
                    matches!(v, JsValue::Function(_) | JsValue::PromiseSettler { .. })
                };
                match method {
                    "then" => {
                        let on_fulfilled = args.first();
                        let on_rejected = args.get(1);
                        let (handler, payload) = match promise.into_state() {
                            PromiseState::Fulfilled(v) => (on_fulfilled, Ok(v)),
                            PromiseState::Rejected(r) => (on_rejected, Err(r)),
                        };
                        match (handler, payload) {
                            (Some(cb), Ok(v)) if is_callable(cb) => {
                                match self.call_callable(cb, vec![v]) {
                                    Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                    Ok(res) => Ok(JsValue::Promise(JsPromise::new(
                                        PromiseState::Fulfilled(res),
                                    ))),
                                    Err(EvalSignal::Throw(e)) => Ok(JsValue::Promise(
                                        JsPromise::new(PromiseState::Rejected(e)),
                                    )),
                                    Err(sig) => Err(sig),
                                }
                            }
                            (Some(cb), Err(r)) if is_callable(cb) => {
                                match self.call_callable(cb, vec![r]) {
                                    Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                    Ok(res) => Ok(JsValue::Promise(JsPromise::new(
                                        PromiseState::Fulfilled(res),
                                    ))),
                                    Err(EvalSignal::Throw(e)) => Ok(JsValue::Promise(
                                        JsPromise::new(PromiseState::Rejected(e)),
                                    )),
                                    Err(sig) => Err(sig),
                                }
                            }
                            (_, Ok(v)) => {
                                Ok(JsValue::Promise(JsPromise::new(PromiseState::Fulfilled(v))))
                            }
                            (_, Err(r)) => {
                                Ok(JsValue::Promise(JsPromise::new(PromiseState::Rejected(r))))
                            }
                        }
                    }
                    "catch" => {
                        let on_rejected = args.first();
                        match promise.into_state() {
                            PromiseState::Fulfilled(v) => {
                                Ok(JsValue::Promise(JsPromise::new(PromiseState::Fulfilled(v))))
                            }
                            PromiseState::Rejected(r) => {
                                if let Some(cb) = on_rejected.filter(|v| is_callable(v)) {
                                    match self.call_callable(cb, vec![r]) {
                                        Ok(JsValue::Promise(p)) => Ok(JsValue::Promise(p)),
                                        Ok(res) => Ok(JsValue::Promise(JsPromise::new(
                                            PromiseState::Fulfilled(res),
                                        ))),
                                        Err(EvalSignal::Throw(e)) => Ok(JsValue::Promise(
                                            JsPromise::new(PromiseState::Rejected(e)),
                                        )),
                                        Err(sig) => Err(sig),
                                    }
                                } else {
                                    Ok(JsValue::Promise(JsPromise::new(PromiseState::Rejected(r))))
                                }
                            }
                        }
                    }
                    "finally" => {
                        if let Some(cb) = args.first().filter(|v| is_callable(v)) {
                            match self.call_callable(cb, Vec::new()) {
                                Ok(JsValue::Promise(p)) => {
                                    if let PromiseState::Rejected(e) = p.into_state() {
                                        return Ok(JsValue::Promise(JsPromise::new(
                                            PromiseState::Rejected(e),
                                        )));
                                    }
                                }
                                Ok(_) => {}
                                Err(EvalSignal::Throw(e)) => {
                                    return Ok(JsValue::Promise(JsPromise::new(
                                        PromiseState::Rejected(e),
                                    )));
                                }
                                Err(sig) => return Err(sig),
                            }
                        }
                        Ok(JsValue::Promise(promise))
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
                    self.from_serde_throw(&parsed)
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
                            m.borrow().keys().cloned().map(JsValue::String).collect()
                        }
                        Some(JsValue::Array(a)) => (0..a.borrow().len())
                            .map(|i| JsValue::String(i.to_string()))
                            .collect(),
                        _ => Vec::new(),
                    };
                    Ok(self.new_array(keys))
                }
                "values" => {
                    let vals = match args.first() {
                        Some(JsValue::Object(m)) => m.borrow().values().cloned().collect(),
                        Some(JsValue::Array(a)) => a.borrow().clone(),
                        _ => Vec::new(),
                    };
                    Ok(self.new_array(vals))
                }
                "entries" => {
                    let pairs: Vec<(String, JsValue)> = match args.first() {
                        Some(JsValue::Object(m)) => m
                            .borrow()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                        _ => Vec::new(),
                    };
                    let mut entries = Vec::with_capacity(pairs.len());
                    for (k, v) in pairs {
                        entries.push(self.new_array(vec![JsValue::String(k), v]));
                    }
                    Ok(self.new_array(entries))
                }
                "fromEntries" => {
                    let mut out = BTreeMap::new();
                    let limit = self.max_value_bytes();
                    let mut total = 0usize;
                    if let Some(JsValue::Array(pairs_arr)) = args.first() {
                        let pairs = pairs_arr.borrow().clone();
                        for pair in pairs {
                            self.tick()?;
                            if let JsValue::Array(kv_arr) = pair {
                                let kv = kv_arr.borrow().clone();
                                if kv.len() >= 2 {
                                    let key =
                                        self.value_to_js_string(&kv[0], "Object.fromEntries")?;
                                    if !check_object_entry_with_active(
                                        &out, &key, &kv[1], &mut total, limit, None,
                                    ) {
                                        return Err(self.range_error("Object.fromEntries"));
                                    }
                                    out.insert(key, kv[1].clone());
                                }
                            }
                        }
                    }
                    Ok(self.new_object(out))
                }
                "assign" => {
                    let target_obj = match args.first() {
                        Some(JsValue::Object(m)) => m.clone(),
                        _ => self.new_object_raw(BTreeMap::new()),
                    };
                    let limit = self.max_value_bytes();
                    let target_ptr = target_obj.ptr_id();
                    let mut total = if args.len() > 1 {
                        let map = target_obj.borrow();
                        object_map_bytes_with_active(&map, None, limit, Some(target_ptr))
                            .ok_or_else(|| self.range_error("Object.assign"))?
                    } else {
                        0
                    };
                    for src in args.iter().skip(1) {
                        if let JsValue::Object(m) = src {
                            let entries: Vec<(String, JsValue)> = m
                                .borrow()
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect();
                            for (k, v) in entries {
                                self.tick()?;
                                {
                                    let target_map = target_obj.borrow();
                                    if !check_object_entry_with_active(
                                        &target_map,
                                        &k,
                                        &v,
                                        &mut total,
                                        limit,
                                        Some(target_ptr),
                                    ) {
                                        return Err(self.range_error("Object.assign"));
                                    }
                                }
                                target_obj.borrow_mut().insert(k, v);
                            }
                        }
                    }
                    Ok(JsValue::Object(target_obj))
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
                            let items = a.borrow().clone();
                            self.charge_steps(items.len())?;
                            items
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
                        Some(JsValue::Object(obj)) => {
                            let map = obj.borrow().clone();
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
                    Ok(self.new_array(raw_items))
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
            JsValue::Array(arr) => {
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
                        let items = arr.borrow().clone();
                        let mut out = if method == "map" {
                            let cap = items.len().min(PTC_MAX_STEPS.saturating_sub(self.steps));
                            Vec::with_capacity(cap)
                        } else {
                            Vec::new()
                        };
                        let mut total = 0usize;
                        for (i, item) in items.iter().enumerate() {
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
                        self.new_array(out)
                    }
                    "reduce" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.reduce requires a callback".into(),
                            ));
                        };
                        let items = arr.borrow().clone();
                        let (mut acc, start_idx) = if let Some(init) = args.get(1) {
                            (init.clone(), 0)
                        } else if !items.is_empty() {
                            (items[0].clone(), 1)
                        } else {
                            return Err(EvalSignal::Throw(JsValue::String(
                                "Reduce of empty array with no initial value".into(),
                            )));
                        };
                        for (i, item) in items.iter().enumerate().skip(start_idx) {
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
                        let items = arr.borrow().clone();
                        let mut found = JsValue::Undefined;
                        for (i, item) in items.iter().enumerate() {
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
                        let items = arr.borrow().clone();
                        let mut idx = -1.0;
                        for (i, item) in items.iter().enumerate() {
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
                        let items = arr.borrow().clone();
                        let mut any = false;
                        for (i, item) in items.iter().enumerate() {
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
                        let items = arr.borrow().clone();
                        let mut all = true;
                        for (i, item) in items.iter().enumerate() {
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
                        let items = arr.borrow().clone();
                        for (i, item) in items.iter().enumerate() {
                            self.call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?;
                        }
                        JsValue::Undefined
                    }
                    "flat" => {
                        let items = arr.borrow().clone();
                        let mut total_len = 0usize;
                        for item in &items {
                            let add = match item {
                                JsValue::Array(inner) => inner.borrow().len(),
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
                        let mut total_bytes = 0usize;
                        for item in &items {
                            match item {
                                JsValue::Array(inner) => {
                                    let inner_guard = inner.borrow();
                                    for elem in inner_guard.iter() {
                                        self.add_value_bytes(elem, &mut total_bytes, "Array.flat")?;
                                    }
                                }
                                other => {
                                    self.add_value_bytes(other, &mut total_bytes, "Array.flat")?;
                                }
                            }
                        }
                        let cap = total_len.min(PTC_MAX_STEPS.saturating_sub(self.steps));
                        let mut out = Vec::with_capacity(cap);
                        for item in items {
                            match item {
                                JsValue::Array(inner) => {
                                    let inner_items = inner.borrow().clone();
                                    if inner_items.is_empty() {
                                        self.tick()?;
                                    } else {
                                        for elem in inner_items {
                                            self.tick()?;
                                            out.push(elem);
                                        }
                                    }
                                }
                                other => {
                                    self.tick()?;
                                    out.push(other);
                                }
                            }
                        }
                        self.new_array(out)
                    }
                    "flatMap" => {
                        let Some(JsValue::Function(f)) = args.first() else {
                            return Err(EvalSignal::Fatal(
                                "Array.flatMap requires a callback".into(),
                            ));
                        };
                        let items = arr.borrow().clone();
                        let mut out = Vec::new();
                        let mut total = 0usize;
                        for (i, item) in items.iter().enumerate() {
                            match self
                                .call_user_fn(f, vec![item.clone(), JsValue::Number(i as f64)])?
                            {
                                JsValue::Array(inner) => {
                                    let inner_items = inner.borrow().clone();
                                    for elem in inner_items {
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
                        self.new_array(out)
                    }
                    "slice" => {
                        let sliced = {
                            let guard = arr.borrow();
                            let len = guard.len() as isize;
                            let start = normalize_slice_idx(
                                args.first().map(|v| v.to_number() as isize).unwrap_or(0),
                                len,
                            );
                            let end = normalize_slice_idx(
                                args.get(1).map(|v| v.to_number() as isize).unwrap_or(len),
                                len,
                            );
                            if start < end {
                                guard[start..end].to_vec()
                            } else {
                                Vec::new()
                            }
                        };
                        self.new_array(sliced)
                    }
                    "concat" => {
                        let items = arr.borrow().clone();
                        let mut total_len = items.len();
                        for arg in &args {
                            let add = match arg {
                                JsValue::Array(a) => a.borrow().len(),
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
                        let mut total_bytes = 0usize;
                        for item in &items {
                            self.add_value_bytes(item, &mut total_bytes, "Array.concat")?;
                        }
                        for arg in &args {
                            match arg {
                                JsValue::Array(a) => {
                                    let guard = a.borrow();
                                    for item in guard.iter() {
                                        self.add_value_bytes(
                                            item,
                                            &mut total_bytes,
                                            "Array.concat",
                                        )?;
                                    }
                                }
                                other => {
                                    self.add_value_bytes(other, &mut total_bytes, "Array.concat")?;
                                }
                            }
                        }
                        let cap = total_len.min(PTC_MAX_STEPS.saturating_sub(self.steps));
                        let mut out = Vec::with_capacity(cap);
                        for item in items {
                            self.tick()?;
                            out.push(item);
                        }
                        for arg in args {
                            match arg {
                                JsValue::Array(a) => {
                                    let arg_items = a.borrow().clone();
                                    for item in arg_items {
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
                        self.new_array(out)
                    }
                    "join" => {
                        let items = arr.borrow().clone();
                        let arr_ptr = arr.ptr_id();
                        let sep = match args.first() {
                            Some(v) => self.value_to_js_string(v, "Array.join")?,
                            None => ",".into(),
                        };
                        let mut min_bytes = sep
                            .len()
                            .checked_mul(items.len().saturating_sub(1))
                            .ok_or_else(|| self.range_error("Array.join"))?;
                        self.check_byte_ceiling(min_bytes, "Array.join")?;
                        for v in &items {
                            self.tick()?;
                            if let JsValue::String(item) = v {
                                min_bytes = min_bytes
                                    .checked_add(item.len())
                                    .ok_or_else(|| self.range_error("Array.join"))?;
                                self.check_byte_ceiling(min_bytes, "Array.join")?;
                            }
                        }
                        let mut out = String::with_capacity(min_bytes);
                        for (i, v) in items.iter().enumerate() {
                            if i > 0 {
                                self.push_bounded_str(&mut out, &sep, "Array.join")?;
                            }
                            if !matches!(v, JsValue::Null | JsValue::Undefined) {
                                self.append_js_string_with_root(
                                    v,
                                    &mut out,
                                    "Array.join",
                                    Some(arr_ptr),
                                )?;
                            }
                        }
                        JsValue::String(out)
                    }
                    "includes" => {
                        let target = args.first().unwrap_or(&JsValue::Undefined);
                        let found = arr.borrow().iter().any(|v| v.strict_eq(target));
                        JsValue::Bool(found)
                    }
                    "indexOf" => {
                        let target = args.first().unwrap_or(&JsValue::Undefined);
                        let pos = arr
                            .borrow()
                            .iter()
                            .position(|v| v.strict_eq(target))
                            .map(|i| i as f64)
                            .unwrap_or(-1.0);
                        JsValue::Number(pos)
                    }
                    "push" => {
                        let arr_ptr = arr.ptr_id();
                        {
                            let guard = arr.borrow();
                            self.check_value_bytes_iter_with_active(
                                guard.iter().chain(args.iter()),
                                "Array.push",
                                Some(arr_ptr),
                            )?;
                        }
                        let mut guard = arr.borrow_mut();
                        guard.extend(args);
                        JsValue::Number(guard.len() as f64)
                    }
                    "pop" => arr.borrow_mut().pop().unwrap_or(JsValue::Undefined),
                    "shift" => {
                        let mut guard = arr.borrow_mut();
                        if guard.is_empty() {
                            JsValue::Undefined
                        } else {
                            guard.remove(0)
                        }
                    }
                    "reverse" => {
                        arr.borrow_mut().reverse();
                        JsValue::Array(arr)
                    }
                    "sort" => {
                        let mut items = arr.borrow().clone();
                        if let Some(JsValue::Function(f)) = args.first() {
                            // Simple insertion sort to propagate EvalResult errors cleanly.
                            for i in 1..items.len() {
                                self.tick()?;
                                let mut j = i;
                                while j > 0 {
                                    let cmp = self
                                        .call_user_fn(
                                            f,
                                            vec![items[j - 1].clone(), items[j].clone()],
                                        )?
                                        .to_number();
                                    if cmp > 0.0 {
                                        items.swap(j - 1, j);
                                        j -= 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                        } else {
                            let cap = items.len().min(PTC_MAX_STEPS.saturating_sub(self.steps));
                            let mut keyed = Vec::with_capacity(cap);
                            for item in items {
                                self.tick()?;
                                let key = self.value_to_js_string(&item, "Array.sort")?;
                                keyed.push((key, item));
                            }
                            keyed.sort_by(|a, b| a.0.cmp(&b.0));
                            items = keyed.into_iter().map(|(_, item)| item).collect();
                        }
                        *arr.borrow_mut() = items;
                        JsValue::Array(arr)
                    }
                    other => {
                        return Err(EvalSignal::Fatal(format!(
                            "TypeError: array.{other} is not a function"
                        )))
                    }
                };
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
                "toLowerCase" => {
                    let op = "String.toLowerCase";
                    if s.is_ascii() {
                        self.check_byte_ceiling(s.len(), op)?;
                        return Ok(JsValue::String(s.to_ascii_lowercase()));
                    }
                    let limit = self.max_value_bytes();
                    let mut out = String::with_capacity(s.len().min(limit));
                    for ch in s.chars() {
                        for mapped in ch.to_lowercase() {
                            let next = out
                                .len()
                                .checked_add(mapped.len_utf8())
                                .ok_or_else(|| self.range_error(op))?;
                            self.check_byte_ceiling(next, op)?;
                            out.push(mapped);
                        }
                    }
                    Ok(JsValue::String(out))
                }
                "toUpperCase" => {
                    let op = "String.toUpperCase";
                    if s.is_ascii() {
                        self.check_byte_ceiling(s.len(), op)?;
                        return Ok(JsValue::String(s.to_ascii_uppercase()));
                    }
                    let limit = self.max_value_bytes();
                    let mut out = String::with_capacity(s.len().min(limit));
                    for ch in s.chars() {
                        for mapped in ch.to_uppercase() {
                            let next = out
                                .len()
                                .checked_add(mapped.len_utf8())
                                .ok_or_else(|| self.range_error(op))?;
                            self.check_byte_ceiling(next, op)?;
                            out.push(mapped);
                        }
                    }
                    Ok(JsValue::String(out))
                }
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
                        Some(JsValue::Regex(pat, flags)) => (pat.clone(), flags.clone()),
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
                        return Ok(self.new_array(Vec::new()));
                    }
                    if let Some(JsValue::Regex(pat, flags)) = args.first() {
                        let re = self.compile_regex(pat, flags)?;
                        let mut out = Vec::new();
                        let mut total = 0usize;
                        let mut last = 0usize;
                        let has_groups = re.captures_len() > 1;
                        if has_groups {
                            for caps in re.captures_iter(&s) {
                                self.tick()?;
                                let Some(m) = caps.get(0) else {
                                    break;
                                };
                                let part = JsValue::String(s[last..m.start()].to_owned());
                                self.add_value_bytes(&part, &mut total, "String.split")?;
                                out.push(part);
                                if limit.is_some_and(|l| out.len() >= l) {
                                    return Ok(self.new_array(out));
                                }
                                for group in caps.iter().skip(1) {
                                    let val = match group {
                                        Some(g) => JsValue::String(g.as_str().to_owned()),
                                        None => JsValue::Undefined,
                                    };
                                    self.add_value_bytes(&val, &mut total, "String.split")?;
                                    out.push(val);
                                    if limit.is_some_and(|l| out.len() >= l) {
                                        return Ok(self.new_array(out));
                                    }
                                }
                                last = m.end();
                            }
                            let tail = JsValue::String(s[last..].to_owned());
                            self.add_value_bytes(&tail, &mut total, "String.split")?;
                            out.push(tail);
                        } else {
                            for part in re.split(&s) {
                                self.tick()?;
                                let val = JsValue::String(part.to_owned());
                                self.add_value_bytes(&val, &mut total, "String.split")?;
                                out.push(val);
                                if limit.is_some_and(|l| out.len() >= l) {
                                    break;
                                }
                            }
                        }
                        return Ok(self.new_array(out));
                    }
                    let sep = match args.first() {
                        None | Some(JsValue::Undefined) => None,
                        Some(v) => Some(self.value_to_js_string(v, "String.split")?),
                    };
                    let mut total = 0usize;
                    let parts: Vec<JsValue> = match sep.as_deref() {
                        None => {
                            let val = JsValue::String(s);
                            self.add_value_bytes(&val, &mut total, "String.split")?;
                            vec![val]
                        }
                        Some("") => {
                            let mut out = Vec::new();
                            for c in s.chars() {
                                self.tick()?;
                                let val = JsValue::String(c.to_string());
                                self.add_value_bytes(&val, &mut total, "String.split")?;
                                out.push(val);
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
                                let val = JsValue::String(p.to_owned());
                                self.add_value_bytes(&val, &mut total, "String.split")?;
                                out.push(val);
                                if limit.is_some_and(|l| out.len() >= l) {
                                    break;
                                }
                            }
                            out
                        }
                    };
                    Ok(self.new_array(parts))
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
                        if let Some(JsValue::Regex(pat, flags)) = args.first() {
                            let re = self.compile_regex(pat, flags)?;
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
                                cb_args
                                    .push(JsValue::Number(s[..m.start()].chars().count() as f64));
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
                    if let Some(JsValue::Regex(pat, flags)) = args.first() {
                        let re = self.compile_regex(pat, flags)?;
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
                                return Ok(JsValue::String(re.replace_all(&s, "").into_owned()));
                            }
                            let mut out_len = s.len();
                            for m in re.find_iter(&s) {
                                self.tick()?;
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
                        let has_named = re.capture_names().flatten().next().is_some();
                        let limit = self.max_value_bytes();
                        let mut out = String::new();
                        let mut last = 0usize;
                        for caps in re.captures_iter(&s) {
                            self.tick()?;
                            let Some(m) = caps.get(0) else {
                                break;
                            };
                            self.push_bounded_str(&mut out, &s[last..m.start()], op)?;
                            expand_ecma_replacement_bounded(
                                &s, &caps, has_named, &repl, &mut out, limit, op,
                            )?;
                            last = m.end();
                            if !is_all {
                                break;
                            }
                        }
                        self.push_bounded_str(&mut out, &s[last..], op)?;
                        return Ok(JsValue::String(out));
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
                    if let Some(JsValue::Regex(pat, flags)) = args.first() {
                        let re = self.compile_regex(pat, flags)?;
                        let mut total = 0usize;
                        if flags.contains('g') {
                            let mut matches = Vec::new();
                            for m in re.find_iter(&s) {
                                self.tick()?;
                                let val = JsValue::String(m.as_str().to_owned());
                                self.add_value_bytes(&val, &mut total, "String.match")?;
                                matches.push(val);
                            }
                            return Ok(if matches.is_empty() {
                                JsValue::Null
                            } else {
                                self.new_array(matches)
                            });
                        }
                        if let Some(caps) = re.captures(&s) {
                            let mut groups = Vec::with_capacity(caps.len());
                            for m in caps.iter() {
                                self.tick()?;
                                let val = m
                                    .map(|v| JsValue::String(v.as_str().to_owned()))
                                    .unwrap_or(JsValue::Undefined);
                                self.add_value_bytes(&val, &mut total, "String.match")?;
                                groups.push(val);
                            }
                            return Ok(self.new_array(groups));
                        }
                        return Ok(JsValue::Null);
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
            JsValue::Regex(pat, flags) if method == "test" => {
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
                let (status_ok, out) = {
                    let guard = receipt.borrow();
                    let ok =
                        guard.get("status").map(JsValue::to_js_string).as_deref() == Some("ok");
                    let output = guard.get("output").map(JsValue::to_js_string);
                    (ok, output)
                };
                if !status_ok {
                    let msg = out.unwrap_or_else(|| "tool call failed".into());
                    return Err(EvalSignal::Fatal(format!(
                        "tools.value on failed receipt: {msg}"
                    )));
                }
                self.decode_tool_output_to_js(&out.unwrap_or_default())
            }
            "parallel" | "callMany" => {
                let Some(JsValue::Array(entries_arr)) = args.first() else {
                    return Err(EvalSignal::Fatal(format!(
                        "tools.{method} requires an array of calls"
                    )));
                };
                let entries = entries_arr.borrow().clone();
                let execution = if method == "parallel" {
                    "parallel".to_owned()
                } else {
                    args.get(1)
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| "auto".into())
                };
                let mut pending = Vec::with_capacity(entries.len());
                for entry in entries {
                    let JsValue::Object(obj) = entry else {
                        return Err(EvalSignal::Fatal(
                            "each call entry must be an object {name, arguments}".into(),
                        ));
                    };
                    let (name, args_val) = {
                        let map = obj.borrow();
                        let name = map
                            .get("name")
                            .map(JsValue::to_js_string)
                            .unwrap_or_default();
                        let args_val = map.get("arguments").cloned();
                        (name, args_val)
                    };
                    let call_args = args_val
                        .as_ref()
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
                    Ok(self.new_array(out))
                } else {
                    self.resolve_promise_all(pending)
                }
            }
            "parseJSON" => {
                let text = args.first().map(JsValue::to_js_string).unwrap_or_default();
                let parsed = parse_exact_json(&text)
                    .map_err(|e| EvalSignal::Throw(JsValue::String(format!("SyntaxError: {e}"))))?;
                self.from_exact_json_owned(parsed)
                    .map_err(|e| EvalSignal::Throw(JsValue::String(e)))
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
                    PtcLocalResult::Original(s) => self.decode_tool_output_to_js(&s),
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
                        self.from_serde(&v)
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
    fn decode_tool_output_with_signal(
        &mut self,
        output: &str,
    ) -> EvalResult<(JsValue, Option<&'static str>)> {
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
                let val = self
                    .from_exact_json_owned(exact)
                    .map_err(EvalSignal::Fatal)?;
                return Ok((val, signal));
            }
        }
        Ok((JsValue::String(output.to_owned()), None))
    }

    fn decode_tool_output_to_js(&mut self, output: &str) -> EvalResult<JsValue> {
        self.decode_tool_output_with_signal(output).map(|(v, _)| v)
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

fn cmp_values(l: &JsValue, r: &JsValue, pred: impl FnOnce(std::cmp::Ordering) -> bool) -> bool {
    match (l, r) {
        (JsValue::String(a), JsValue::String(b)) => pred(a.cmp(b)),
        (JsValue::BigInt(a), JsValue::BigInt(b)) => pred(a.cmp(b)),
        (JsValue::BigInt(a), JsValue::Number(b)) => cmp_bigint_f64(*a, *b).is_some_and(pred),
        (JsValue::Number(a), JsValue::BigInt(b)) => cmp_bigint_f64(*b, *a)
            .map(std::cmp::Ordering::reverse)
            .is_some_and(pred),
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
    if host.is_cancelled() {
        return PtcExecutionResult {
            status: "error",
            value: Value::Null,
            observe_reason: None,
            kept: Vec::new(),
            child_calls: Vec::new(),
            error: Some("Cancelled: PTC execution cancelled".into()),
            stats: PtcExecutionStats::new("error"),
        };
    }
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
    let child_calls = std::mem::take(&mut vm.child_receipts);
    let kept = std::mem::take(&mut vm.kept);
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
                kept,
                child_calls,
                error: None,
                stats,
            }
        }
        Err(EvalSignal::Return(val)) => {
            let serialized = match val {
                JsValue::Promise(state) => match state.into_state() {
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
                            kept,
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
                            kept,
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
                        kept,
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
                    kept,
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
                kept,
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
                kept,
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
                kept,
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
                kept,
                child_calls,
                error: Some("SyntaxError: illegal break/continue outside loop".into()),
                stats,
            }
        }
    }
}

//! Pure-Rust bounded SSE diagnostics ring, value sanitization, and
//! context-local provider payload capture engine
//! (`lib/llm/diagnostics.py`, `lib/llm/payload_capture.py`).

use std::collections::VecDeque;

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub const ANOMALY_RING_LINES: usize = 400;
pub const ANOMALY_RING_BYTES: usize = 256 * 1024;
pub const ANOMALY_BLOCK_MAX_CHARS: usize = 512 * 1024;
pub const RAW_SSE_LINE_MAX_CHARS: usize = 64 * 1024;

// ── Bounded text & JSON sanitization ─────────────────────────────────────

pub fn bound_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let char_count = text.chars().count();
    if char_count <= limit {
        return text.to_owned();
    }
    let marker_reserve = format!("\n… <log policy omitted {char_count} chars> …\n");
    let reserve_chars = marker_reserve.chars().count();
    let available = limit.saturating_sub(reserve_chars).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available - head;
    let head_text: String = text.chars().take(head).collect();
    let tail_start = char_count - tail;
    let tail_text: String = text.chars().skip(tail_start).collect();
    let omitted = char_count - head - tail;
    format!("{head_text}\n… <log policy omitted {omitted} chars> …\n{tail_text}")
}

pub fn sanitize_value(
    value: &Value,
    depth: usize,
    max_depth: usize,
    max_items: usize,
    max_string_chars: usize,
) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Value::String("<non-finite-number>".to_owned());
                }
            }
            value.clone()
        }
        Value::String(s) => Value::String(bound_text(s, max_string_chars)),
        Value::Object(map) => {
            if depth >= max_depth {
                return Value::String("<max-depth>".to_owned());
            }
            let item_limit = max_items.max(1);
            let value_len = map.len();
            let truncated = value_len > item_limit;
            let retained_limit = if truncated {
                item_limit - 1
            } else {
                item_limit
            };
            let mut out = Map::new();
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx >= retained_limit {
                    break;
                }
                let safe_key = bound_text(k, 128);
                out.insert(
                    safe_key,
                    sanitize_value(v, depth + 1, max_depth, max_items, max_string_chars),
                );
            }
            if truncated {
                out.insert(
                    "<truncated>".to_owned(),
                    Value::String(format!("{} more field(s)", value_len - retained_limit)),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            if depth >= max_depth {
                return Value::String("<max-depth>".to_owned());
            }
            let item_limit = max_items.max(1);
            let value_len = arr.len();
            let truncated = value_len > item_limit;
            let retained_limit = if truncated {
                item_limit - 1
            } else {
                item_limit
            };
            let mut out: Vec<Value> = arr
                .iter()
                .take(retained_limit)
                .map(|v| sanitize_value(v, depth + 1, max_depth, max_items, max_string_chars))
                .collect();
            if truncated {
                out.push(Value::String(format!(
                    "<{} more item(s)>",
                    value_len - retained_limit
                )));
            }
            Value::Array(out)
        }
    }
}

fn safe_payload_value_inner(value: &Value, depth: usize, budget: &mut i64) -> Value {
    *budget -= 1;
    if depth >= 10 || *budget < 0 {
        return Value::String("<diagnostic limit>".to_owned());
    }
    match value {
        Value::String(s) => Value::String(bound_text(s, RAW_SSE_LINE_MAX_CHARS)),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if *budget <= 0 {
                    out.insert(
                        "<omitted>".to_owned(),
                        Value::String("diagnostic limit".to_owned()),
                    );
                    break;
                }
                out.insert(
                    bound_text(k, 128),
                    safe_payload_value_inner(v, depth + 1, budget),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::new();
            for v in arr {
                if *budget <= 0 {
                    out.push(Value::String("<diagnostic limit>".to_owned()));
                    break;
                }
                out.push(safe_payload_value_inner(v, depth + 1, budget));
            }
            Value::Array(out)
        }
        other => sanitize_value(other, 0, 5, 50, 2_000),
    }
}

pub fn diag_safe_payload_value(value: &Value) -> Value {
    let mut budget = 512i64;
    safe_payload_value_inner(value, 0, &mut budget)
}

/// Format JSON with Python's default `json.dumps(..., ensure_ascii=False)` spacing (`", "`, `": "`).
pub fn dumps_py_default(value: &Value) -> String {
    let mut out = String::new();
    write_py_default(&mut out, value);
    out
}

fn write_py_default(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(_) => {
            if let Ok(encoded) = serde_json::to_string(value) {
                out.push_str(&encoded);
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_default(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Ok(ek) = serde_json::to_string(k) {
                    out.push_str(&ek);
                }
                out.push_str(": ");
                write_py_default(out, v);
            }
            out.push('}');
        }
    }
}

pub fn diag_raw_sse_enabled(filter: &str, model: &str) -> bool {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "1" {
        return true;
    }
    model.contains(trimmed)
}

pub fn diag_safe_sse_payload(payload: &str, capture_payload: bool) -> String {
    if payload == "[DONE]" {
        return "data: [DONE]".to_owned();
    }
    let char_len = payload.chars().count();
    if !capture_payload || char_len > RAW_SSE_LINE_MAX_CHARS {
        return format!("data: <omitted payload chars={char_len}>");
    }
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return format!("data: <malformed payload chars={char_len}>"),
    };
    let safe = diag_safe_payload_value(&parsed);
    let line = format!("data: {}", dumps_py_default(&safe));
    bound_text(&line, RAW_SSE_LINE_MAX_CHARS)
}

pub fn diag_safe_sse_line(line: &str, capture_payload: bool) -> String {
    if let Some(rest) = line.strip_prefix("data:") {
        return diag_safe_sse_payload(rest.trim_start_matches(' '), capture_payload);
    }
    bound_text(line, RAW_SSE_LINE_MAX_CHARS)
}

pub fn diag_body_snapshot(body: &Value) -> Value {
    let Some(obj) = body.as_object() else {
        return json!({});
    };
    let mut snapshot = Map::new();
    for key in [
        "model",
        "thinking",
        "effort",
        "temperature",
        "top_p",
        "top_k",
        "max_tokens",
        "stream",
        "reasoning_split",
    ] {
        if let Some(v) = obj.get(key) {
            snapshot.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(oc) = obj.get("output_config").and_then(Value::as_object) {
        if let Some(eff) = oc.get("effort").and_then(Value::as_str) {
            if matches!(eff, "low" | "medium" | "high" | "xhigh" | "max") {
                snapshot.insert("output_config".to_owned(), json!({"effort": eff}));
            }
        }
    }
    let msg_count = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let tools_count = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    snapshot.insert("_messages_count".to_owned(), json!(msg_count));
    snapshot.insert("_tools_count".to_owned(), json!(tools_count));
    let safe = sanitize_value(&Value::Object(snapshot), 0, 5, 20, 1_000);
    if safe.is_object() {
        safe
    } else {
        json!({})
    }
}

// ── Stateful RawSseRing ──────────────────────────────────────────────────

pub struct RawSseRing {
    pub enabled: bool,
    pub model: String,
    pub trace_id: String,
    pub body_snapshot: Value,
    pub ring: VecDeque<String>,
    pub ring_bytes: usize,
    pub chunk_count: usize,
    pub byte_count: usize,
    pub anomaly_dumped: bool,
    pub t0_wall: f64,
    pub t0_started: f64,
}

impl RawSseRing {
    pub fn new(enabled: bool, model: String, trace_id: String, body: &Value, t0_wall: f64) -> Self {
        let body_snapshot = diag_body_snapshot(body);
        Self {
            enabled,
            model,
            trace_id,
            body_snapshot,
            ring: VecDeque::with_capacity(ANOMALY_RING_LINES.min(64)),
            ring_bytes: 0,
            chunk_count: 0,
            byte_count: 0,
            anomaly_dumped: false,
            t0_wall,
            t0_started: 0.0,
        }
    }

    fn retain_safe_line(&mut self, safe_line: String, record_write: bool) -> Value {
        let line_bytes = safe_line.len();
        if self.ring.len() == ANOMALY_RING_LINES {
            if let Some(evicted) = self.ring.pop_front() {
                self.ring_bytes = self.ring_bytes.saturating_sub(evicted.len());
            }
        }
        self.ring_bytes += line_bytes;
        self.ring.push_back(safe_line.clone());
        while self.ring_bytes > ANOMALY_RING_BYTES {
            if let Some(evicted) = self.ring.pop_front() {
                self.ring_bytes = self.ring_bytes.saturating_sub(evicted.len());
            } else {
                break;
            }
        }
        if record_write {
            self.chunk_count += 1;
            self.byte_count += line_bytes;
        }
        json!({
            "safe_line": safe_line,
            "line_bytes": line_bytes,
            "ring_lines": self.ring.len(),
            "ring_bytes": self.ring_bytes,
            "chunk_count": self.chunk_count,
            "byte_count": self.byte_count,
        })
    }

    pub fn retain_line(
        &mut self,
        sse_line: &str,
        capture_payload: Option<bool>,
        record_write: bool,
    ) -> Value {
        let capture = capture_payload.unwrap_or(self.enabled);
        let safe = diag_safe_sse_line(sse_line, capture);
        self.retain_safe_line(safe, record_write)
    }

    pub fn retain_payload(
        &mut self,
        data: &str,
        capture_payload: Option<bool>,
        record_write: bool,
    ) -> Value {
        let capture = capture_payload.unwrap_or(self.enabled);
        let safe = diag_safe_sse_payload(data, capture);
        self.retain_safe_line(safe, record_write)
    }

    pub fn format_header(&mut self, ts: &str, t0: f64) -> Value {
        self.t0_started = t0;
        let model = bound_text(&self.model, 256);
        let trace_id = bound_text(&self.trace_id, 256);
        let body_json = dumps_py_default(&self.body_snapshot);
        let sep_eq = "=".repeat(80);
        let sep_dash = "-".repeat(80);
        let text = format!(
            "\n{sep_eq}\n[{ts}] REQUEST model={model} trace={trace_id}\nbody={body_json}\n{sep_dash}\n"
        );
        json!({ "text": text })
    }

    pub fn format_anomaly(&mut self, reason: &str, summary: &Value, ts: &str, now: f64) -> Value {
        if self.anomaly_dumped {
            return json!({
                "already_dumped": true,
                "text": "",
                "safe_reason": "",
                "trace_id": self.trace_id,
                "ring_lines": self.ring.len(),
                "ring_bytes": self.ring_bytes,
            });
        }
        self.anomaly_dumped = true;
        let elapsed = now - self.t0_wall;
        let safe_summary = sanitize_value(summary, 0, 5, 30, 2_000);
        let model = bound_text(&self.model, 256);
        let trace_id = bound_text(&self.trace_id, 256);
        let safe_reason = bound_text(reason, 128);
        let sep_eq = "=".repeat(80);
        let sep_dash = "-".repeat(80);
        let mut text = format!(
            "\n{sep_eq}\n[{ts}] ANOMALY reason={safe_reason} model={model} trace={trace_id} elapsed={elapsed:.2}s\nbody={}\nsummary={}\nring_lines={} ring_bytes={}\n{sep_dash}\n",
            dumps_py_default(&self.body_snapshot),
            dumps_py_default(&safe_summary),
            self.ring.len(),
            self.ring_bytes,
        );
        for raw_line in &self.ring {
            text.push_str(raw_line);
            text.push('\n');
        }
        text.push_str(&sep_eq);
        text.push('\n');
        let bounded = bound_text(&text, ANOMALY_BLOCK_MAX_CHARS);
        json!({
            "already_dumped": false,
            "text": bounded,
            "safe_reason": safe_reason,
            "trace_id": trace_id,
            "ring_lines": self.ring.len(),
            "ring_bytes": self.ring_bytes,
        })
    }

    pub fn format_footer(
        &self,
        summary: &Value,
        now: f64,
        chunk_count: Option<usize>,
        byte_count: Option<usize>,
    ) -> Value {
        let elapsed = if self.t0_started > 0.0 {
            now - self.t0_started
        } else {
            0.0
        };
        let safe_summary = sanitize_value(summary, 0, 5, 30, 2_000);
        let lines = chunk_count.unwrap_or(self.chunk_count);
        let bytes = byte_count.unwrap_or(self.byte_count);
        let sep_dash = "-".repeat(80);
        let sep_eq = "=".repeat(80);
        let text = format!(
            "{sep_dash}\nSUMMARY elapsed={elapsed:.2}s lines={lines} bytes={bytes} {}\n{sep_eq}\n",
            dumps_py_default(&safe_summary),
        );
        json!({ "text": text })
    }
}

// ── Stateful PayloadCaptureEngine ────────────────────────────────────────

#[derive(Clone, Debug)]
struct CaptureStreamRow {
    model: String,
    trace_id: String,
    model_truncated: bool,
    trace_id_truncated: bool,
    finalized: bool,
    delivery_state: String,
    observed_events: usize,
}

#[derive(Clone, Debug)]
struct CaptureEventRow {
    stream: usize,
    data: String,
}

pub struct PayloadCaptureEngine {
    pub owner_user_id: Value,
    pub label: String,
    pub max_bytes: usize,
    pub max_events: usize,
    streams: Vec<CaptureStreamRow>,
    events: Vec<CaptureEventRow>,
    bytes: usize,
    closed: bool,
    incomplete: bool,
}

impl PayloadCaptureEngine {
    pub fn new(
        owner_user_id: Value,
        request_label: Option<&str>,
        max_bytes: Option<i64>,
        max_events: Option<i64>,
    ) -> Result<Self, RpcError> {
        let Some(label) = request_label else {
            return Err(RpcError::value_error(
                "capture label must contain 1..160 characters",
            ));
        };
        let label_chars = label.chars().count();
        if !(1..=160).contains(&label_chars) {
            return Err(RpcError::value_error(
                "capture label must contain 1..160 characters",
            ));
        }
        let (Some(mb), Some(me)) = (max_bytes, max_events) else {
            return Err(RpcError::value_error(
                "capture requires explicit positive byte/event bounds",
            ));
        };
        if mb <= 0 || me <= 0 {
            return Err(RpcError::value_error(
                "capture requires explicit positive byte/event bounds",
            ));
        }
        Ok(Self {
            owner_user_id,
            label: label.to_owned(),
            max_bytes: mb as usize,
            max_events: me as usize,
            streams: Vec::new(),
            events: Vec::new(),
            bytes: 0,
            closed: false,
            incomplete: false,
        })
    }

    pub fn new_stream(&mut self, model: Option<&str>, trace_id: Option<&str>) -> Option<usize> {
        if self.closed || self.streams.len() >= self.max_events {
            self.incomplete = true;
            return None;
        }
        let index = self.streams.len();
        let (m_str, m_trunc) = match model {
            Some(s) => {
                let len = s.chars().count();
                (s.chars().take(256).collect(), len > 256)
            }
            None => (String::new(), false),
        };
        let (t_str, t_trunc) = match trace_id {
            Some(s) => {
                let len = s.chars().count();
                (s.chars().take(256).collect(), len > 256)
            }
            None => (String::new(), false),
        };
        self.streams.push(CaptureStreamRow {
            model: m_str,
            trace_id: t_str,
            model_truncated: m_trunc,
            trace_id_truncated: t_trunc,
            finalized: false,
            delivery_state: "unknown".to_owned(),
            observed_events: 0,
        });
        Some(index)
    }

    pub fn record(&mut self, stream: Option<usize>, data: &str) {
        let Some(idx) = stream else {
            return;
        };
        let Some(row) = self.streams.get_mut(idx) else {
            return;
        };
        row.observed_events += 1;
        if self.closed {
            self.incomplete = true;
            return;
        }
        let size = data.len();
        if self.events.len() >= self.max_events || self.bytes.saturating_add(size) > self.max_bytes
        {
            self.incomplete = true;
            return;
        }
        self.events.push(CaptureEventRow {
            stream: idx,
            data: data.to_owned(),
        });
        self.bytes += size;
    }

    pub fn finish(&mut self, stream: Option<usize>, state: &str, malformed: bool) {
        let Some(idx) = stream else {
            return;
        };
        if let Some(row) = self.streams.get_mut(idx) {
            row.finalized = true;
            row.delivery_state = state.to_owned();
        }
        if malformed {
            self.incomplete = true;
        }
    }

    pub fn failed(&mut self) {
        self.incomplete = true;
    }

    pub fn close(&mut self) {
        if self.streams.iter().any(|r| !r.finalized) {
            self.incomplete = true;
        }
        self.closed = true;
    }

    pub fn snapshot(&self) -> Value {
        let streams: Vec<Value> = self
            .streams
            .iter()
            .map(|r| {
                json!({
                    "model": r.model,
                    "trace_id": r.trace_id,
                    "model_truncated": r.model_truncated,
                    "trace_id_truncated": r.trace_id_truncated,
                    "finalized": r.finalized,
                    "delivery_state": r.delivery_state,
                    "observed_events": r.observed_events,
                })
            })
            .collect();
        let events: Vec<Value> = self
            .events
            .iter()
            .map(|e| {
                json!({
                    "stream": e.stream,
                    "data": e.data,
                })
            })
            .collect();
        json!({
            "contract_version": "tofu-provider-payload-capture/v1",
            "source_kind": "decoded_consumed_event_text",
            "owner_user_id": self.owner_user_id,
            "request_label": self.label,
            "max_bytes": self.max_bytes,
            "max_events": self.max_events,
            "retained_bytes": self.bytes,
            "closed": self.closed,
            "coverage_complete": self.closed && !self.events.is_empty() && !self.incomplete,
            "streams": streams,
            "events": events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_sse_and_ring() {
        assert!(!diag_raw_sse_enabled("", "claude"));
        assert!(diag_raw_sse_enabled("1", "claude"));
        assert!(diag_raw_sse_enabled("opus", "claude-opus-4"));
        assert_eq!(diag_safe_sse_payload("[DONE]", false), "data: [DONE]");
        assert_eq!(
            diag_safe_sse_payload("{\"a\":1}", false),
            "data: <omitted payload chars=7>"
        );
        assert_eq!(diag_safe_sse_payload("{\"a\":1}", true), "data: {\"a\": 1}");

        let body = json!({
            "model": "claude-opus-4",
            "output_config": {"effort": "high", "format": {"secret": "x"}},
            "messages": [{"role": "user", "content": "hi"}],
            "tools": []
        });
        let mut ring = RawSseRing::new(true, "claude-opus-4".into(), "tr1".into(), &body, 100.0);
        ring.retain_line("data: {\"x\": 1}", None, true);
        let anom = ring.format_anomaly(
            "empty_stop",
            &json!({"chunks": 1}),
            "2026-01-01 00:00:00",
            102.5,
        );
        assert_eq!(anom["already_dumped"], false);
        assert!(anom["text"]
            .as_str()
            .unwrap()
            .contains("ANOMALY reason=empty_stop"));
        let anom2 = ring.format_anomaly("empty_stop", &json!({}), "2026-01-01 00:00:00", 103.0);
        assert_eq!(anom2["already_dumped"], true);
    }

    #[test]
    fn test_payload_capture_lifecycle() {
        let mut cap =
            PayloadCaptureEngine::new(json!(42), Some("req-1"), Some(100), Some(10)).unwrap();
        let s = cap.new_stream(Some("gpt-5"), Some("tr1")).unwrap();
        cap.record(Some(s), "{\"ok\":1}");
        cap.finish(Some(s), "provider_finished", false);
        cap.close();
        let snap = cap.snapshot();
        assert_eq!(snap["coverage_complete"], true);
        assert_eq!(snap["retained_bytes"], 8);
        assert_eq!(snap["events"].as_array().unwrap().len(), 1);
    }
}

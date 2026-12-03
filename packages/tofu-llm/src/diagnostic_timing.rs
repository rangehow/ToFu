//! Pure-Rust stateful request-local diagnostic timing engine.
//!
//! Owns field sanitization, bounded phase samples/events/names, stage totals,
//! counters, late-phase event generation, and terminal immutable snapshots.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

pub const MAX_PHASE_SAMPLES: usize = 48;
pub const MAX_PHASE_NAMES: usize = 48;
pub const MAX_PHASE_EVENTS: usize = 96;

pub const ALLOWED_FIELDS: &[&str] = &[
    "kind",
    "job_id",
    "conversation_id",
    "turn_id",
    "task_id",
    "model",
    "provider_id",
    "protocol",
    "trace_id",
    "route_id",
    "transport",
    "status_code",
    "error_type",
    "error_code",
    "measurement",
    "response_headers_ms",
    "response_body_ms",
    "first_content_ms",
    "after_first_content_ms",
    "headers_observed",
    "body_complete",
    "reasoning_chars",
    "output_chars",
    "output_tokens",
    "reasoning_tokens",
    "queue_cancelled",
    "header_observations",
    "first_response_headers_ms",
    "response_parse_ms",
    "translation_outcome",
];

fn round_ms(v: f64) -> f64 {
    let r = (v * 1000.0).round_ties_even() / 1000.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn sanitize_fields(values: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in values {
        if !ALLOWED_FIELDS.contains(&key.as_str()) || value.is_null() {
            continue;
        }
        match value {
            Value::Bool(b) => {
                out.insert(key.clone(), Value::Bool(*b));
            }
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    out.insert(key.clone(), Value::from(i));
                } else if let Some(f) = n.as_f64() {
                    if !n.is_u64() && f.is_finite() {
                        out.insert(key.clone(), Value::from(f));
                    }
                }
            }
            Value::String(s) => {
                let truncated: String = s.chars().take(128).collect();
                out.insert(key.clone(), Value::String(truncated));
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Debug)]
struct StageTotal {
    count: u64,
    errors: u64,
    total_ms: f64,
    max_ms: f64,
}

#[derive(Clone, Debug)]
struct PhaseState {
    ordinal: u64,
    name: String,
    parent: Option<u64>,
    started: f64,
    fields: Map<String, Value>,
}

pub struct DiagnosticTimingEngine {
    pub timing_id: String,
    pub started: f64,
    pub identity: Map<String, Value>,
    ordinal: u64,
    events: usize,
    dropped: usize,
    totals_order: Vec<String>,
    totals: HashMap<String, StageTotal>,
    open_phases: HashMap<u64, PhaseState>,
    active_order: Vec<u64>,
    samples: Vec<Value>,
    last_request: Map<String, Value>,
    uncounted_stages: usize,
    http_response_headers: i64,
    http_429_headers: i64,
    http_transport_errors: i64,
    closed: bool,
    summary: Option<Value>,
}

impl DiagnosticTimingEngine {
    pub fn new(timing_id: String, kind: &str, identity: &Map<String, Value>, started: f64) -> Self {
        let mut raw_id = Map::new();
        raw_id.insert("kind".to_owned(), Value::String(kind.to_owned()));
        for (k, v) in identity {
            raw_id.insert(k.clone(), v.clone());
        }
        let clean_id = sanitize_fields(&raw_id);
        Self {
            timing_id,
            started,
            identity: clean_id,
            ordinal: 0,
            events: 0,
            dropped: 0,
            totals_order: Vec::new(),
            totals: HashMap::new(),
            open_phases: HashMap::new(),
            active_order: Vec::new(),
            samples: Vec::new(),
            last_request: Map::new(),
            uncounted_stages: 0,
            http_response_headers: 0,
            http_429_headers: 0,
            http_transport_errors: 0,
            closed: false,
            summary: None,
        }
    }

    fn build_event(
        &mut self,
        event: &str,
        payload: Map<String, Value>,
        bounded: bool,
    ) -> Option<Value> {
        if bounded {
            if self.events >= MAX_PHASE_EVENTS {
                self.dropped += 1;
                return None;
            }
            self.events += 1;
        }
        let mut record = Map::new();
        record.insert("event".to_owned(), Value::String(event.to_owned()));
        record.insert(
            "timing_id".to_owned(),
            Value::String(self.timing_id.clone()),
        );
        for (k, v) in &self.identity {
            record.insert(k.clone(), v.clone());
        }
        for (k, v) in payload {
            record.insert(k, v);
        }
        Some(Value::Object(record))
    }

    pub fn start(
        &mut self,
        raw_name: Option<&str>,
        parent: Option<u64>,
        started: f64,
        fields: &Map<String, Value>,
    ) -> Value {
        let name: String = match raw_name {
            Some(s) => s.chars().take(64).collect(),
            None => "unknown".to_owned(),
        };
        self.ordinal += 1;
        let ordinal = self.ordinal;
        let clean_fields = sanitize_fields(fields);
        let phase = PhaseState {
            ordinal,
            name: name.clone(),
            parent,
            started,
            fields: clean_fields.clone(),
        };
        self.open_phases.insert(ordinal, phase);

        if self.closed {
            let mut payload = Map::new();
            payload.insert("phase".to_owned(), Value::String(name.clone()));
            payload.insert("span_id".to_owned(), Value::from(ordinal));
            payload.insert(
                "parent_span_id".to_owned(),
                parent.map(Value::from).unwrap_or(Value::Null),
            );
            for (k, v) in &clean_fields {
                payload.insert(k.clone(), v.clone());
            }
            let ev = self.build_event("late_phase_start", payload, true);
            return json!({
                "ordinal": ordinal,
                "name": name,
                "fields": Value::Object(clean_fields),
                "added_active": false,
                "emit_event": ev,
            });
        }

        if !self.totals.contains_key(&name) && self.totals.len() < MAX_PHASE_NAMES {
            self.totals_order.push(name.clone());
            self.totals.insert(
                name.clone(),
                StageTotal {
                    count: 0,
                    errors: 0,
                    total_ms: 0.0,
                    max_ms: 0.0,
                },
            );
        }
        if !self.totals.contains_key(&name) {
            self.uncounted_stages += 1;
        }
        let added_active = if self.active_order.len() < MAX_PHASE_SAMPLES {
            self.active_order.push(ordinal);
            true
        } else {
            false
        };
        let mut payload = Map::new();
        payload.insert("phase".to_owned(), Value::String(name.clone()));
        payload.insert("span_id".to_owned(), Value::from(ordinal));
        payload.insert(
            "parent_span_id".to_owned(),
            parent.map(Value::from).unwrap_or(Value::Null),
        );
        payload.insert(
            "offset_ms".to_owned(),
            Value::from(round_ms((started - self.started) * 1000.0)),
        );
        for (k, v) in &clean_fields {
            payload.insert(k.clone(), v.clone());
        }
        let ev = self.build_event("phase_start", payload, true);
        json!({
            "ordinal": ordinal,
            "name": name,
            "fields": Value::Object(clean_fields),
            "added_active": added_active,
            "emit_event": ev,
        })
    }

    pub fn annotate(&mut self, ordinal: u64, fields: &Map<String, Value>) -> Map<String, Value> {
        let clean = sanitize_fields(fields);
        if let Some(phase) = self.open_phases.get_mut(&ordinal) {
            for (k, v) in &clean {
                phase.fields.insert(k.clone(), v.clone());
            }
        }
        clean
    }

    pub fn observe(
        &mut self,
        ordinal: u64,
        phase_name: &str,
        fields: &Map<String, Value>,
    ) -> Value {
        let clean = self.annotate(ordinal, fields);
        let name = self
            .open_phases
            .get(&ordinal)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| phase_name.to_owned());
        let mut payload = Map::new();
        payload.insert("phase".to_owned(), Value::String(name));
        payload.insert("span_id".to_owned(), Value::from(ordinal));
        for (k, v) in &clean {
            payload.insert(k.clone(), v.clone());
        }
        let ev = self.build_event("phase_observation", payload, true);
        json!({
            "fields": Value::Object(clean),
            "emit_event": ev,
        })
    }

    pub fn finish_phase(&mut self, ordinal: u64, outcome: &str, now: f64) -> Value {
        let Some(phase) = self.open_phases.remove(&ordinal) else {
            return json!({"already_closed": true, "emit_event": Value::Null});
        };
        if let Some(pos) = self.active_order.iter().position(|&id| id == ordinal) {
            self.active_order.remove(pos);
        }
        if matches!(
            phase.name.as_str(),
            "provider_send" | "provider_call" | "provider_stream"
        ) {
            for (k, v) in &phase.fields {
                self.last_request.insert(k.clone(), v.clone());
            }
            self.last_request
                .insert("outcome".to_owned(), Value::String(outcome.to_owned()));
        }
        let duration = ((now - phase.started) * 1000.0).max(0.0);
        let duration_rounded = round_ms(duration);

        let mut payload = Map::new();
        payload.insert("phase".to_owned(), Value::String(phase.name.clone()));
        payload.insert("span_id".to_owned(), Value::from(phase.ordinal));
        payload.insert(
            "parent_span_id".to_owned(),
            phase.parent.map(Value::from).unwrap_or(Value::Null),
        );
        payload.insert("duration_ms".to_owned(), Value::from(duration_rounded));
        payload.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
        for (k, v) in &phase.fields {
            payload.insert(k.clone(), v.clone());
        }

        if self.closed {
            let ev = self.build_event("late_phase_complete", payload, true);
            return json!({"already_closed": false, "emit_event": ev});
        }

        if phase.name == "http_request" && outcome != "ok" {
            self.http_transport_errors += 1;
        }
        if let Some(total) = self.totals.get_mut(&phase.name) {
            total.count += 1;
            if outcome != "ok" {
                total.errors += 1;
            }
            total.total_ms += duration;
            if duration > total.max_ms {
                total.max_ms = duration;
            }
        }
        if self.samples.len() < MAX_PHASE_SAMPLES {
            self.samples.push(Value::Object(payload.clone()));
        }
        let ev = self.build_event("phase_complete", payload, true);
        json!({"already_closed": false, "emit_event": ev})
    }

    pub fn count(&mut self, name: &str, delta: i64) {
        if self.closed {
            return;
        }
        match name {
            "http_response_headers" => self.http_response_headers += delta,
            "http_429_headers" => self.http_429_headers += delta,
            "http_transport_errors" => self.http_transport_errors += delta,
            _ => {}
        }
    }

    pub fn open_children(&self, parent_id: Option<u64>) -> Vec<u64> {
        self.active_order
            .iter()
            .copied()
            .filter(|id| {
                self.open_phases
                    .get(id)
                    .is_some_and(|p| p.parent == parent_id)
            })
            .collect()
    }

    /// Finish all open direct children of `parent_id` in one Rust call.
    /// When `error_type` is present, annotates each child with `error_type` and
    /// optional `error_code` and finishes with outcome `"error"`; otherwise `"ok"`.
    pub fn finish_subtree(
        &mut self,
        parent_id: Option<u64>,
        error_type: Option<&str>,
        error_code: Option<&Value>,
        now: f64,
    ) -> Value {
        let child_ids = self.open_children(parent_id);
        let mut finished_ordinals: Vec<u64> = Vec::with_capacity(child_ids.len());
        let mut emit_events: Vec<Value> = Vec::new();
        let outcome = if error_type.is_some() { "error" } else { "ok" };

        let mut err_fields = Map::new();
        if let Some(et) = error_type {
            err_fields.insert("error_type".to_owned(), Value::String(et.to_owned()));
            if let Some(ec) = error_code {
                if !ec.is_null() {
                    err_fields.insert("error_code".to_owned(), ec.clone());
                }
            }
        }

        for cid in child_ids {
            if !err_fields.is_empty() {
                self.annotate(cid, &err_fields);
            }
            let res = self.finish_phase(cid, outcome, now);
            if res.get("already_closed").and_then(Value::as_bool) != Some(true) {
                finished_ordinals.push(cid);
                if let Some(ev) = res.get("emit_event").filter(|v| !v.is_null()) {
                    emit_events.push(ev.clone());
                }
            }
        }
        json!({
            "finished_ordinals": finished_ordinals,
            "emit_events": emit_events,
        })
    }

    pub fn snapshot(&self, now: f64) -> Value {
        if let Some(summary) = &self.summary {
            return summary.clone();
        }
        let mut stages = Map::new();
        for name in &self.totals_order {
            if let Some(total) = self.totals.get(name) {
                stages.insert(
                    name.clone(),
                    json!({
                        "count": total.count,
                        "errors": total.errors,
                        "total_ms": round_ms(total.total_ms),
                        "max_ms": round_ms(total.max_ms),
                    }),
                );
            }
        }
        let mut active_spans = Vec::new();
        for id in &self.active_order {
            if let Some(p) = self.open_phases.get(id) {
                active_spans.push(json!({
                    "phase": p.name,
                    "span_id": p.ordinal,
                    "elapsed_ms": round_ms(((now - p.started) * 1000.0).max(0.0)),
                }));
            }
        }
        let coverage = if self.ordinal as usize > MAX_PHASE_SAMPLES
            || self.dropped > 0
            || self.uncounted_stages > 0
        {
            "sampled"
        } else {
            "complete"
        };
        json!({
            "timing_id": self.timing_id,
            "elapsed_ms": round_ms(((now - self.started) * 1000.0).max(0.0)),
            "measurement": "monotonic_inclusive_phases",
            "stages": Value::Object(stages),
            "samples": self.samples,
            "active_spans": active_spans,
            "sample_limit": MAX_PHASE_SAMPLES,
            "event_limit": MAX_PHASE_EVENTS,
            "events_suppressed": self.dropped,
            "uncounted_stage_occurrences": self.uncounted_stages,
            "last_provider_request": Value::Object(self.last_request.clone()),
            "counters": {
                "http_response_headers": self.http_response_headers,
                "http_429_headers": self.http_429_headers,
                "http_transport_errors": self.http_transport_errors,
            },
            "coverage": coverage,
            "unobserved": ["dns", "tcp_tls", "provider_internal_queue", "nonstream_first_token"],
        })
    }

    pub fn complete(&mut self, outcome: &str, now: f64) -> Value {
        if self.closed {
            return json!({"already_closed": true, "emit_event": Value::Null});
        }
        let snap = self.snapshot(now);
        self.summary = Some(snap.clone());
        self.closed = true;
        let mut payload = match snap {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        payload.remove("samples");
        payload.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
        let ev = self.build_event("summary", payload, false);
        json!({"already_closed": false, "emit_event": ev})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timing_nested_and_bounded() {
        let id = Map::new();
        let mut eng = DiagnosticTimingEngine::new("tid1".into(), "synthetic", &id, 0.0);
        let p1 = eng.start(Some("engine_total"), None, 0.0, &Map::new());
        let o1 = p1["ordinal"].as_u64().unwrap();
        let mut f = Map::new();
        f.insert("trace_id".into(), Value::String("abc".into()));
        f.insert("headers".into(), json!({"Authorization": "secret"}));
        let p2 = eng.start(Some("http_request"), Some(o1), 1.0, &f);
        let o2 = p2["ordinal"].as_u64().unwrap();
        assert!(p2["fields"].get("headers").is_none());
        assert_eq!(p2["fields"]["trace_id"], "abc");
        eng.finish_phase(o2, "ok", 3.0);
        eng.finish_phase(o1, "ok", 4.0);
        eng.complete("completed", 4.0);
        let snap = eng.snapshot(99.0);
        assert_eq!(snap["elapsed_ms"], 4000.0);
        assert_eq!(snap["stages"]["engine_total"]["total_ms"], 4000.0);
        assert_eq!(snap["stages"]["http_request"]["total_ms"], 2000.0);
    }
}

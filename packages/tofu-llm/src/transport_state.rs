//! Pure-Rust streaming transport progress state machine, unified sync/async
//! idle watchdog engine, transport error classification, retry planning,
//! stream-outcome routing, and egress-recovery step planning
//! (`lib/llm/_transport.py`, `stream.py`, `astream.py`, `egress_recovery.py`).

use serde_json::{json, Value};

pub const MAX_DIAGNOSTICS: usize = 4;
pub const MAX_DIAGNOSTIC_CHARS: usize = 240;

pub const SILENT_STREAM_DEADLINE_SECONDS: f64 = 900.0;
pub const SILENT_STREAM_DEADLINE_CAUSE: &str = "stream_silence";
pub const MAX_STREAM_RETRIES: i64 = 4;
pub const RETRY_BACKOFF_BASE: f64 = 3.0;
pub const RETRY_BACKOFF_MAX: f64 = 30.0;
pub const RETRY_JITTER: f64 = 1.0;
pub const DEFAULT_ABORT_POLL_INTERVAL: f64 = 0.5;
pub const MIN_IDLE_STREAM_TIMEOUT_S: f64 = 30.0;

pub const CALLER_BOUND_EXPIRY_CAUSES: &[&str] =
    &["attempt_deadline", "response_headers", "stream_silence"];

fn round_ms_i64(seconds: f64) -> i64 {
    (seconds.max(0.0) * 1000.0).round_ties_even() as i64
}

fn normalize_diagnostic(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_DIAGNOSTIC_CHARS).collect()
}

// ── StreamProgressEngine ─────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct StreamProgressEngine {
    pub timeout_s: f64,
    pub request_started_at: f64,
    pub last_transport_activity_at: f64,
    pub last_semantic_progress_at: f64,
    pub response_headers_seen: bool,
    pub transport_byte_count: usize,
    pub sse_event_count: usize,
    pub reasoning_chars: usize,
    pub reasoning_chunks: usize,
    pub content_chars: usize,
    pub content_chunks: usize,
    pub tool_call_count: usize,
    pub tool_argument_chars: usize,
    pub tool_argument_chunks: usize,
    pub output_channel: String,
    pub tool_call_name: String,
    pub tool_call_id: String,
    pub tool_call_opened_at: f64,
    pub provider_finish_seen: bool,
    pub done_seen: bool,
    pub client_aborted: bool,
    pub semantic_timeout: bool,
    pub malformed_frame_count: usize,
    pub diagnostics: Vec<String>,
}

impl StreamProgressEngine {
    pub fn new(timeout_s: f64, started_at: f64) -> Self {
        let timeout = if timeout_s.is_finite() {
            timeout_s.max(0.0)
        } else {
            0.0
        };
        let origin = if started_at.is_finite() {
            started_at
        } else {
            0.0
        };
        Self {
            timeout_s: timeout,
            request_started_at: origin,
            last_transport_activity_at: origin,
            last_semantic_progress_at: origin,
            response_headers_seen: false,
            transport_byte_count: 0,
            sse_event_count: 0,
            reasoning_chars: 0,
            reasoning_chunks: 0,
            content_chars: 0,
            content_chunks: 0,
            tool_call_count: 0,
            tool_argument_chars: 0,
            tool_argument_chunks: 0,
            output_channel: String::new(),
            tool_call_name: String::new(),
            tool_call_id: String::new(),
            tool_call_opened_at: origin,
            provider_finish_seen: false,
            done_seen: false,
            client_aborted: false,
            semantic_timeout: false,
            malformed_frame_count: 0,
            diagnostics: Vec::new(),
        }
    }

    pub fn mark_response_headers(&mut self, now: f64) {
        self.response_headers_seen = true;
        self.last_transport_activity_at = now;
    }

    pub fn mark_transport_activity(&mut self, now: f64) {
        self.last_transport_activity_at = now;
    }

    pub fn mark_actionable_output(&mut self, now: f64) {
        self.last_semantic_progress_at = now;
    }

    pub fn mark_transport_bytes(&mut self, byte_count: usize, now: f64) {
        if byte_count == 0 {
            return;
        }
        self.transport_byte_count += byte_count;
        self.last_transport_activity_at = now;
    }

    pub fn mark_sse_event(&mut self, now: f64) {
        self.sse_event_count += 1;
        self.last_transport_activity_at = now;
    }

    pub fn mark_reasoning(&mut self, text: Option<&str>, now: f64) -> bool {
        let Some(s) = text else {
            return false;
        };
        if s.trim().is_empty() {
            return false;
        }
        self.reasoning_chars += s.chars().count();
        self.reasoning_chunks += 1;
        self.output_channel = "reasoning".to_owned();
        self.last_semantic_progress_at = now;
        true
    }

    pub fn mark_content(&mut self, text: Option<&str>, now: f64) -> bool {
        let Some(s) = text else {
            return false;
        };
        if s.trim().is_empty() {
            return false;
        }
        self.content_chars += s.chars().count();
        self.content_chunks += 1;
        self.output_channel = "content".to_owned();
        self.last_semantic_progress_at = now;
        true
    }

    pub fn mark_tool_delta(
        &mut self,
        recognized: bool,
        argument_delta: Option<&str>,
        name: Option<&str>,
        call_id: Option<&str>,
        now: f64,
    ) -> (bool, Option<Value>) {
        let argument = argument_delta.unwrap_or("");
        if !recognized && argument.is_empty() {
            return (false, None);
        }
        if recognized {
            self.tool_call_count += 1;
            self.tool_call_name = name.map(|s| s.trim().to_owned()).unwrap_or_default();
            self.tool_call_id = call_id.unwrap_or("").to_owned();
            self.tool_call_opened_at = now;
        }
        if !argument.is_empty() {
            self.tool_argument_chars += argument.chars().count();
            self.tool_argument_chunks += 1;
        }
        self.output_channel = "tool_call".to_owned();
        self.last_semantic_progress_at = now;
        let status = if recognized {
            Some(self.wait_status(now))
        } else {
            None
        };
        (true, status)
    }

    pub fn mark_provider_finish(&mut self) {
        self.provider_finish_seen = true;
    }

    pub fn mark_done(&mut self, now: f64) {
        self.done_seen = true;
        self.last_transport_activity_at = now;
    }

    pub fn mark_client_aborted(&mut self) {
        self.client_aborted = true;
    }

    pub fn mark_semantic_timeout(&mut self) {
        self.semantic_timeout = true;
    }

    pub fn mark_malformed(&mut self, count: usize, diagnostics: &[String]) {
        self.malformed_frame_count += count;
        for raw in diagnostics {
            if self.diagnostics.len() >= MAX_DIAGNOSTICS {
                break;
            }
            let normalized = normalize_diagnostic(raw);
            if !normalized.is_empty() {
                self.diagnostics.push(normalized);
            }
        }
    }

    pub fn timed_out(&self, now: f64) -> bool {
        if self.timeout_s <= 0.0 || self.provider_finish_seen || self.client_aborted {
            return false;
        }
        now - self.last_semantic_progress_at >= self.timeout_s
    }

    pub fn remaining_seconds(&self, now: f64) -> Option<f64> {
        if self.timeout_s <= 0.0 || self.provider_finish_seen || self.client_aborted {
            return None;
        }
        Some((self.timeout_s - (now - self.last_semantic_progress_at)).max(0.0))
    }

    pub fn transport_idle_seconds(&self, now: f64) -> f64 {
        (now - self.last_transport_activity_at).max(0.0)
    }

    pub fn transport_timed_out(&self, timeout_s: Option<f64>, now: f64) -> bool {
        let Some(t) = timeout_s else {
            return false;
        };
        if !t.is_finite() || t <= 0.0 {
            return false;
        }
        self.transport_idle_seconds(now) >= t
    }

    pub fn transport_remaining_seconds(&self, timeout_s: Option<f64>, now: f64) -> Option<f64> {
        let t = timeout_s?;
        if !t.is_finite() || t <= 0.0 {
            return None;
        }
        Some((t - self.transport_idle_seconds(now)).max(0.0))
    }

    pub fn wait_status(&self, now: f64) -> Value {
        let has_semantic_progress = self.reasoning_chunks > 0
            || self.content_chunks > 0
            || self.tool_call_count > 0
            || self.tool_argument_chunks > 0;
        let preparing = self.output_channel == "tool_call";
        let kind = if preparing {
            "preparing_tool_call"
        } else if has_semantic_progress {
            "stream_stalled"
        } else if self.response_headers_seen {
            "waiting_event"
        } else {
            "waiting_headers"
        };
        json!({
            "kind": kind,
            "request_elapsed_s": (now - self.request_started_at).max(0.0),
            "transport_idle_s": (now - self.last_transport_activity_at).max(0.0),
            "semantic_idle_s": (now - self.last_semantic_progress_at).max(0.0),
            "response_headers_seen": self.response_headers_seen,
            "transport_byte_count": self.transport_byte_count,
            "sse_event_count": self.sse_event_count,
            "reasoning_chars": self.reasoning_chars,
            "content_chars": self.content_chars,
            "tool_call_count": self.tool_call_count,
            "tool_name": if preparing { self.tool_call_name.as_str() } else { "" },
            "tool_call_id": if preparing { self.tool_call_id.as_str() } else { "" },
            "tool_call_elapsed_s": if preparing { (now - self.tool_call_opened_at).max(0.0) } else { 0.0 },
        })
    }

    pub fn evidence(&self, now: f64) -> Value {
        json!({
            "request_elapsed_ms": round_ms_i64(now - self.request_started_at),
            "response_headers_seen": self.response_headers_seen,
            "transport_byte_count": self.transport_byte_count,
            "sse_event_count": self.sse_event_count,
            "reasoning_chars": self.reasoning_chars,
            "reasoning_chunks": self.reasoning_chunks,
            "content_chars": self.content_chars,
            "content_chunks": self.content_chunks,
            "tool_call_count": self.tool_call_count,
            "tool_argument_chars": self.tool_argument_chars,
            "tool_argument_chunks": self.tool_argument_chunks,
            "provider_finish_seen": self.provider_finish_seen,
            "done_seen": self.done_seen,
            "malformed_frame_count": self.malformed_frame_count,
            "semantic_progress_timeout": self.semantic_timeout,
            "semantic_idle_timeout_ms": round_ms_i64(self.timeout_s),
            "empty_response": false,
            "tool_payload_missing": false,
            "tool_payload_missing_cause": "",
            "client_aborted": self.client_aborted,
            "last_semantic_progress_age_ms": round_ms_i64(now - self.last_semantic_progress_at),
            "last_transport_activity_age_ms": round_ms_i64(now - self.last_transport_activity_at),
            "diagnostics": self.diagnostics,
        })
    }

    pub fn snapshot(&self, now: f64) -> Value {
        let elapsed_ms = round_ms_i64(now - self.request_started_at);
        let last_progress_ms = round_ms_i64(now - self.last_semantic_progress_at);
        json!({
            "timeout_s": self.timeout_s,
            "request_elapsed_s": (elapsed_ms as f64) / 1000.0,
            "last_progress_age_s": (last_progress_ms as f64) / 1000.0,
            "reasoning_chars": self.reasoning_chars,
            "reasoning_chunks": self.reasoning_chunks,
            "content_chars": self.content_chars,
            "content_chunks": self.content_chunks,
            "tool_calls": self.tool_call_count,
            "actionable_output_seen": self.content_chunks > 0
                || self.tool_call_count > 0
                || self.tool_argument_chunks > 0,
        })
    }
}

// ── WatchdogEngine ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct WatchdogConfig {
    pub progress_handle: Option<u64>,
    pub heartbeat_interval: f64,
    pub abort_poll_interval: f64,
    pub has_abort_check: bool,
    pub has_on_beat: bool,
    pub has_on_progress: bool,
    pub idle_timeout: f64,
    pub silence_deadline: f64,
    pub started_at: f64,
    pub async_mode: bool,
}

#[derive(Clone, Debug)]
pub struct WatchdogEngine {
    pub progress_handle: Option<u64>,
    pub heartbeat_interval: f64,
    pub abort_poll_interval: f64,
    pub has_abort_check: bool,
    pub has_on_beat: bool,
    pub has_on_progress: bool,
    pub idle_timeout: f64,
    pub silence_deadline: f64,
    pub attempt_deadline: Option<f64>,
    pub read_deadline: Option<f64>,
    pub last_beat: f64,
    pub last_progress_beat: f64,
    pub async_mode: bool,
    pub aborted: bool,
    pub idle_timed_out: bool,
    pub attempt_deadline_expired: bool,
    pub read_deadline_expired: bool,
    pub silence_deadline_expired: bool,
    pub done: bool,
}

impl WatchdogEngine {
    pub fn new(cfg: WatchdogConfig) -> Self {
        let interval = if cfg.heartbeat_interval.is_finite() {
            cfg.heartbeat_interval.max(0.0)
        } else {
            0.0
        };
        let poll = if cfg.abort_poll_interval.is_finite() && cfg.abort_poll_interval > 0.0 {
            cfg.abort_poll_interval
        } else {
            DEFAULT_ABORT_POLL_INTERVAL
        };
        let idle = if cfg.idle_timeout.is_finite() {
            cfg.idle_timeout.max(0.0)
        } else {
            0.0
        };
        let silence = if cfg.silence_deadline.is_finite() {
            cfg.silence_deadline.max(0.0)
        } else {
            0.0
        };
        Self {
            progress_handle: cfg.progress_handle,
            heartbeat_interval: interval,
            abort_poll_interval: poll,
            has_abort_check: cfg.has_abort_check,
            has_on_beat: cfg.has_on_beat,
            has_on_progress: cfg.has_on_progress,
            idle_timeout: idle,
            silence_deadline: silence,
            attempt_deadline: None,
            read_deadline: None,
            last_beat: cfg.started_at,
            last_progress_beat: cfg.started_at,
            async_mode: cfg.async_mode,
            aborted: false,
            idle_timed_out: false,
            attempt_deadline_expired: false,
            read_deadline_expired: false,
            silence_deadline_expired: false,
            done: false,
        }
    }

    pub fn beats_on(&self) -> bool {
        self.heartbeat_interval > 0.0 && (self.has_on_beat || self.has_on_progress)
    }

    pub fn should_start(&self) -> bool {
        !self.done
            && (self.beats_on()
                || self.has_abort_check
                || self.idle_timeout > 0.0
                || self.read_deadline.is_some()
                || self.attempt_deadline.is_some()
                || self.silence_deadline > 0.0)
    }

    pub fn arm(
        &mut self,
        kind: &str,
        seconds: Option<f64>,
        now: f64,
        progress: Option<&mut StreamProgressEngine>,
    ) -> Value {
        let mut armed = false;
        match kind {
            "silence_deadline" => {
                if let Some(s) = seconds {
                    if s.is_finite() && s > 0.0 {
                        self.silence_deadline = s;
                        armed = true;
                    }
                }
            }
            "attempt_deadline" => {
                if let Some(s) = seconds {
                    if s.is_finite() && s > 0.0 {
                        self.attempt_deadline = Some(now + s);
                        armed = true;
                    }
                }
            }
            "read_deadline" => {
                if let Some(s) = seconds {
                    if s.is_finite() {
                        self.read_deadline = Some(now + s);
                        armed = true;
                    }
                }
            }
            "stream_idle" => {
                if let Some(s) = seconds {
                    if s.is_finite() && s > 0.0 {
                        if let Some(p) = progress {
                            p.mark_transport_activity(now);
                        }
                        self.idle_timeout = s;
                        armed = true;
                    }
                }
            }
            "cancel" => {
                self.done = true;
                armed = true;
            }
            "reset_beats" => {
                self.last_beat = now;
                self.last_progress_beat = now;
                armed = true;
            }
            _ => {}
        }
        json!({
            "armed": armed,
            "should_start": self.should_start(),
        })
    }

    pub fn flags_value(&self) -> Value {
        json!({
            "aborted": self.aborted,
            "idle_timed_out": self.idle_timed_out,
            "attempt_deadline_expired": self.attempt_deadline_expired,
            "read_deadline_expired": self.read_deadline_expired,
            "silence_deadline_expired": self.silence_deadline_expired,
            "done": self.done,
        })
    }

    pub fn step(
        &mut self,
        now: f64,
        abort_triggered: bool,
        progress: Option<&StreamProgressEngine>,
        fallback_idle_s: Option<f64>,
        fallback_wait_status: Option<&Value>,
    ) -> Value {
        if self.done {
            return json!({
                "stop": true,
                "terminal_reason": "done",
                "fire_on_progress": false,
                "progress_status": Value::Null,
                "fire_on_beat": false,
                "beat_idle_s": Value::Null,
                "wait_s": 0.0,
                "flags": self.flags_value(),
            });
        }
        if abort_triggered {
            self.aborted = true;
            return json!({
                "stop": true,
                "terminal_reason": "aborted",
                "fire_on_progress": false,
                "progress_status": Value::Null,
                "fire_on_beat": false,
                "beat_idle_s": Value::Null,
                "wait_s": 0.0,
                "flags": self.flags_value(),
            });
        }
        if let Some(ad) = self.attempt_deadline {
            if now >= ad {
                self.attempt_deadline_expired = true;
                return json!({
                    "stop": true,
                    "terminal_reason": "attempt_deadline",
                    "fire_on_progress": false,
                    "progress_status": Value::Null,
                    "fire_on_beat": false,
                    "beat_idle_s": Value::Null,
                    "wait_s": 0.0,
                    "flags": self.flags_value(),
                });
            }
        }
        if let Some(rd) = self.read_deadline {
            if now >= rd {
                self.read_deadline_expired = true;
                return json!({
                    "stop": true,
                    "terminal_reason": "read_deadline",
                    "fire_on_progress": false,
                    "progress_status": Value::Null,
                    "fire_on_beat": false,
                    "beat_idle_s": Value::Null,
                    "wait_s": 0.0,
                    "flags": self.flags_value(),
                });
            }
        }

        let idle = if let Some(ov) = fallback_idle_s {
            ov.max(0.0)
        } else if let Some(p) = progress {
            p.transport_idle_seconds(now)
        } else {
            0.0
        };
        if self.idle_timeout > 0.0 && idle >= self.idle_timeout {
            self.idle_timed_out = true;
            return json!({
                "stop": true,
                "terminal_reason": "idle_timeout",
                "fire_on_progress": false,
                "progress_status": Value::Null,
                "fire_on_beat": false,
                "beat_idle_s": Value::Null,
                "wait_s": 0.0,
                "flags": self.flags_value(),
            });
        }
        if self.silence_deadline > 0.0 && idle >= self.silence_deadline {
            self.silence_deadline_expired = true;
            return json!({
                "stop": true,
                "terminal_reason": "silence_deadline",
                "fire_on_progress": false,
                "progress_status": Value::Null,
                "fire_on_beat": false,
                "beat_idle_s": Value::Null,
                "wait_s": 0.0,
                "flags": self.flags_value(),
            });
        }

        let mut fire_on_progress = false;
        let mut progress_status = Value::Null;
        let mut fire_on_beat = false;
        let mut beat_idle_s = Value::Null;

        if self.async_mode {
            if self.beats_on()
                && idle >= self.heartbeat_interval
                && (now - self.last_beat) >= self.heartbeat_interval
            {
                self.last_beat = now;
                if self.has_on_progress {
                    fire_on_progress = true;
                    progress_status = match progress {
                        Some(p) => p.wait_status(now),
                        None => fallback_wait_status.cloned().unwrap_or(Value::Null),
                    };
                }
                if self.has_on_beat {
                    fire_on_beat = true;
                    beat_idle_s = json!(idle);
                }
            }
        } else {
            if self.has_on_progress
                && self.heartbeat_interval > 0.0
                && (now - self.last_progress_beat) >= self.heartbeat_interval
            {
                let status = match progress {
                    Some(p) => Some(p.wait_status(now)),
                    None => fallback_wait_status.cloned(),
                };
                if let Some(st) = status {
                    let semantic_idle = st
                        .get("semantic_idle_s")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let kind = st.get("kind").and_then(Value::as_str).unwrap_or("");
                    if semantic_idle >= self.heartbeat_interval || kind == "preparing_tool_call" {
                        self.last_progress_beat = now;
                        fire_on_progress = true;
                        progress_status = st;
                    }
                }
            }
            if self.beats_on()
                && idle >= self.heartbeat_interval
                && (now - self.last_beat) >= self.heartbeat_interval
            {
                self.last_beat = now;
                if self.has_on_beat {
                    fire_on_beat = true;
                    beat_idle_s = json!(idle);
                }
            }
        }

        let mut wait = if self.has_abort_check {
            self.abort_poll_interval
        } else {
            self.heartbeat_interval
        };
        if self.beats_on() {
            wait = wait.min(self.heartbeat_interval);
        }
        if self.idle_timeout > 0.0 {
            if wait <= 0.0 {
                wait = self.idle_timeout;
            } else {
                wait = wait.min(self.idle_timeout);
            }
            let idle_remaining = (self.idle_timeout - idle).max(0.0).max(0.01);
            if wait <= 0.0 {
                wait = idle_remaining;
            } else {
                wait = wait.min(idle_remaining);
            }
        }
        if self.silence_deadline > 0.0 {
            let remaining = (self.silence_deadline - idle).max(0.01);
            wait = if wait > 0.0 {
                wait.min(remaining)
            } else {
                remaining
            };
        }
        if let Some(rd) = self.read_deadline {
            let remaining = (rd - now).max(0.001);
            wait = if wait > 0.0 {
                wait.min(remaining)
            } else {
                remaining
            };
        }
        if let Some(ad) = self.attempt_deadline {
            let remaining = (ad - now).max(0.001);
            wait = if wait > 0.0 {
                wait.min(remaining)
            } else {
                remaining
            };
        }
        let min_wait = if self.async_mode { 0.01 } else { 0.001 };
        wait = wait.max(min_wait);

        json!({
            "stop": false,
            "terminal_reason": Value::Null,
            "fire_on_progress": fire_on_progress,
            "progress_status": progress_status,
            "fire_on_beat": fire_on_beat,
            "beat_idle_s": beat_idle_s,
            "wait_s": wait,
            "flags": self.flags_value(),
        })
    }
}

// ── Stateless transport helpers ──────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct TransportErrorInput {
    pub is_request_transport_error: bool,
    pub is_network_request_cancelled: bool,
    pub is_routes_exhausted: bool,
    pub is_httpx_connect_error: bool,
    pub is_httpx_pool_timeout: bool,
    pub is_timeout_exception: bool,
    pub is_requests_connection_error: bool,
    pub has_httpx_write_timeout: bool,
    pub has_connect_timeout: bool,
    pub has_timeout_write_msg: bool,
    pub has_requests_ssl_or_cert: bool,
    pub has_ssl_error: bool,
    pub has_read_timeout: bool,
    pub cause_type: String,
    pub base_url: String,
    pub write_timeout: Option<f64>,
    pub read_timeout: Option<f64>,
    pub request_bytes: Option<i64>,
}

pub fn transport_classify_error(input: &TransportErrorInput) -> Value {
    if input.is_request_transport_error {
        return json!({
            "action": "passthrough",
        });
    }
    if input.is_network_request_cancelled {
        return json!({
            "action": "AbortedError",
            "message": "User aborted before request delivery",
        });
    }
    if input.is_routes_exhausted {
        return json!({
            "action": "SubscriptionConnectionError",
            "base_url": input.base_url,
        });
    }
    let typed_upload_timeout = input.has_httpx_write_timeout;
    if !typed_upload_timeout && input.has_connect_timeout {
        return json!({
            "action": "EndpointUnreachableError",
            "message": format!(
                "Endpoint unreachable during TCP/TLS connection setup ({})",
                input.cause_type
            ),
            "base_url": input.base_url,
        });
    }
    if typed_upload_timeout || input.has_timeout_write_msg {
        return json!({
            "action": "RequestUploadTimeoutError",
            "base_url": input.base_url,
            "timeout_seconds": input.write_timeout,
            "request_bytes": input.request_bytes,
            "cause_type": input.cause_type,
        });
    }
    if input.has_requests_ssl_or_cert {
        return json!({
            "action": "RequestTransportError",
            "failure_stage": "tls",
            "reason": "tls_error",
            "base_url": input.base_url,
            "cause_type": input.cause_type,
        });
    }
    if input.is_httpx_connect_error {
        if input.has_ssl_error {
            return json!({
                "action": "RequestTransportError",
                "failure_stage": "tls",
                "reason": "tls_error",
                "base_url": input.base_url,
                "cause_type": input.cause_type,
            });
        }
        return json!({
            "action": "EndpointUnreachableError",
            "message": format!(
                "Endpoint unreachable during connection setup ({})",
                input.cause_type
            ),
            "base_url": input.base_url,
        });
    }
    if input.is_httpx_pool_timeout {
        return json!({
            "action": "RequestTransportError",
            "failure_stage": "pool",
            "reason": "timeout",
            "base_url": input.base_url,
            "cause_type": input.cause_type,
        });
    }
    if input.has_read_timeout {
        return json!({
            "action": "ResponseReadTimeoutError",
            "base_url": input.base_url,
            "timeout_seconds": input.read_timeout,
            "cause_type": input.cause_type,
        });
    }
    if input.is_timeout_exception {
        return json!({
            "action": "RequestTransportError",
            "failure_stage": "connection",
            "reason": "timeout",
            "base_url": input.base_url,
            "cause_type": input.cause_type,
        });
    }
    if input.is_requests_connection_error {
        return json!({
            "action": "RequestTransportError",
            "failure_stage": "connection",
            "reason": "delivery_ambiguous",
            "base_url": input.base_url,
            "cause_type": input.cause_type,
        });
    }
    json!({
        "action": "RequestTransportError",
        "failure_stage": "connection",
        "reason": "connection_error",
        "base_url": input.base_url,
        "cause_type": input.cause_type,
    })
}

pub fn transport_resolve_idle_timeout_env(
    primary_name: &str,
    primary_value: Option<&str>,
    aliases: &[(String, Option<String>)],
) -> Value {
    let mut configured = primary_value.map(ToOwned::to_owned);
    let mut configured_by = primary_name.to_owned();
    let mut warnings: Vec<String> = Vec::new();

    if configured.is_none() {
        for (alias_name, alias_val) in aliases {
            if let Some(v) = alias_val {
                configured = Some(v.clone());
                configured_by = alias_name.clone();
                warnings.push(format!(
                    "[Transport] {alias_name} is deprecated; use {primary_name}. The value now bounds transport inactivity, and keep-alives renew it."
                ));
                break;
            }
        }
    }
    let raw = configured.unwrap_or_else(|| "0".to_owned());
    let parsed: f64 = match raw.trim().parse::<f64>() {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!(
                "[Transport] invalid {configured_by}={raw:?}; stream idle timeout disabled: {err}"
            ));
            return json!({
                "seconds": 0.0,
                "warnings": warnings,
            });
        }
    };
    if !parsed.is_finite() {
        warnings.push(format!(
            "[Transport] non-finite {configured_by}={raw:?}; stream idle timeout disabled"
        ));
        return json!({
            "seconds": 0.0,
            "warnings": warnings,
        });
    }
    let seconds = if parsed <= 0.0 {
        0.0
    } else {
        parsed.max(MIN_IDLE_STREAM_TIMEOUT_S)
    };
    json!({
        "seconds": seconds,
        "warnings": warnings,
    })
}

pub fn transport_resolve_idle_timeout_symbol(value: &Value) -> Value {
    let parsed = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    let seconds = match parsed {
        Some(v) if v.is_finite() => v.max(0.0),
        _ => 0.0,
    };
    json!({
        "seconds": seconds,
        "warnings": [],
    })
}

pub fn transport_retry_plan(
    attempt: i64,
    max_retries: Option<i64>,
    aborted: bool,
    is_subscription_connection_error: bool,
    cause_type: Option<&str>,
    jitter_unit: Option<f64>,
) -> Value {
    let retries = max_retries.unwrap_or(MAX_STREAM_RETRIES);
    let total_attempts = 1 + retries;
    if let Some(ct) = cause_type {
        if CALLER_BOUND_EXPIRY_CAUSES.contains(&ct) {
            return json!({
                "action": "reraise",
                "reason": "caller_bound_expiry",
                "wait_s": 0.0,
                "total_attempts": total_attempts,
                "log_level": "",
            });
        }
    }
    if attempt < retries {
        if aborted {
            return json!({
                "action": "abort",
                "abort_message": "User aborted before retry",
                "wait_s": 0.0,
                "total_attempts": total_attempts,
                "log_level": "debug",
            });
        }
        let wait = if is_subscription_connection_error {
            0.0
        } else {
            let exp = if (0..30).contains(&attempt) {
                (1u64 << (attempt as u32)) as f64
            } else {
                RETRY_BACKOFF_MAX
            };
            let base = (RETRY_BACKOFF_BASE * exp).min(RETRY_BACKOFF_MAX);
            let ju = jitter_unit
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(-1.0, 1.0))
                .unwrap_or(0.0);
            base + ju * RETRY_JITTER
        };
        return json!({
            "action": "retry",
            "wait_s": wait,
            "total_attempts": total_attempts,
            "attempt_num": attempt + 1,
            "log_level": "warning",
        });
    }
    json!({
        "action": "reraise",
        "reason": "exhausted",
        "wait_s": 0.0,
        "total_attempts": total_attempts,
        "log_level": "error",
    })
}

pub fn transport_stream_outcome_plan(state: &str) -> Value {
    match state {
        "no_actionable_output" => json!({
            "failure_stage": "no_actionable_output",
            "report_network": true,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        "semantic_progress_timeout" => json!({
            "failure_stage": "semantic_progress_timeout",
            "report_network": true,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        "malformed_stream" => json!({
            "failure_stage": "stream_decode",
            "report_network": true,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        "premature_close" => json!({
            "failure_stage": "midstream_close",
            "report_network": true,
            "network_ok": false,
            "network_failure_kind": "midstream_close",
        }),
        "client_aborted" => json!({
            "failure_stage": Value::Null,
            "report_network": false,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        "empty_response" | "tool_payload_missing" => json!({
            "failure_stage": "provider_stream_invalid",
            "report_network": true,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        "provider_finished" => json!({
            "failure_stage": Value::Null,
            "report_network": true,
            "network_ok": true,
            "network_failure_kind": Value::Null,
        }),
        _ => json!({
            "failure_stage": "provider_stream_invalid",
            "report_network": true,
            "network_ok": false,
            "network_failure_kind": "provider_stream_invalid",
        }),
    }
}

fn recovery_wait_status(kind: &str, elapsed_s: f64) -> Value {
    json!({
        "kind": kind,
        "request_elapsed_s": elapsed_s,
        "transport_idle_s": 0.0,
        "semantic_idle_s": 0.0,
        "response_headers_seen": false,
        "transport_byte_count": 0,
        "sse_event_count": 0,
        "reasoning_chars": 0,
        "content_chars": 0,
        "tool_call_count": 0,
        "tool_name": "",
        "tool_call_id": "",
        "tool_call_elapsed_s": 0.0,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn egress_recovery_step(
    phase: &str,
    url: &str,
    started_at: f64,
    now: f64,
    timeout_s: f64,
    aborted: bool,
    waited: bool,
    retry_after_s: Option<f64>,
) -> Value {
    let timeout = if timeout_s.is_finite() {
        timeout_s.max(0.0)
    } else {
        0.0
    };
    let elapsed = now - started_at;
    match phase {
        "recovered" => {
            if waited {
                json!({
                    "action": "notify_recovered",
                    "elapsed_s": elapsed,
                    "wait_status": recovery_wait_status("network_recovered", elapsed),
                })
            } else {
                json!({
                    "action": "ok",
                    "elapsed_s": elapsed,
                    "wait_status": Value::Null,
                })
            }
        }
        "delay" => {
            if aborted {
                return json!({
                    "action": "abort",
                    "elapsed_s": elapsed,
                    "abort_message": "Aborted while waiting for network recovery",
                });
            }
            if timeout > 0.0 && elapsed >= timeout {
                return json!({
                    "action": "timeout",
                    "elapsed_s": elapsed,
                    "timeout_error": {
                        "failure_stage": "connect",
                        "reason": "timeout",
                        "timeout_seconds": timeout,
                        "base_url": url,
                    },
                });
            }
            let ra = retry_after_s.unwrap_or(0.05);
            let mut delay = ra.clamp(0.05, 1.0);
            if timeout > 0.0 {
                delay = delay.min((timeout - elapsed).max(0.0));
            }
            json!({
                "action": "sleep",
                "elapsed_s": elapsed,
                "delay_s": delay,
                "waited": true,
                "wait_status": recovery_wait_status("network_recovery", elapsed),
            })
        }
        _ => {
            // "check"
            if aborted {
                return json!({
                    "action": "abort",
                    "elapsed_s": elapsed,
                    "abort_message": "Aborted while waiting for network recovery",
                });
            }
            if timeout > 0.0 && elapsed >= timeout {
                return json!({
                    "action": "timeout",
                    "elapsed_s": elapsed,
                    "timeout_error": {
                        "failure_stage": "connect",
                        "reason": "timeout",
                        "timeout_seconds": timeout,
                        "base_url": url,
                    },
                });
            }
            json!({
                "action": "ok",
                "elapsed_s": elapsed,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stream_progress_lifecycle() {
        let mut p = StreamProgressEngine::new(30.0, 100.0);
        assert_eq!(p.wait_status(101.0)["kind"], "waiting_headers");
        p.mark_response_headers(102.0);
        assert_eq!(p.wait_status(103.0)["kind"], "waiting_event");
        p.mark_transport_bytes(128, 104.0);
        p.mark_sse_event(105.0);
        assert!(!p.mark_reasoning(Some("   "), 106.0));
        assert!(p.mark_reasoning(Some("thinking..."), 106.0));
        assert_eq!(p.wait_status(107.0)["kind"], "stream_stalled");

        let (marked, st) = p.mark_tool_delta(
            true,
            Some("{\"a\":"),
            Some(" read_file "),
            Some("tc_1"),
            108.0,
        );
        assert!(marked);
        let st = st.unwrap();
        assert_eq!(st["kind"], "preparing_tool_call");
        assert_eq!(st["tool_name"], "read_file");
        assert_eq!(st["tool_call_id"], "tc_1");

        assert!(!p.timed_out(130.0));
        assert!(p.timed_out(138.0));
        p.mark_provider_finish();
        assert!(!p.timed_out(200.0));
        assert!(p.remaining_seconds(200.0).is_none());

        let ev = p.evidence(110.0);
        assert_eq!(ev["request_elapsed_ms"], 10_000);
        assert_eq!(ev["tool_call_count"], 1);
        assert_eq!(ev["reasoning_chunks"], 1);
    }

    #[test]
    fn test_watchdog_sync_and_async() {
        let mut p = StreamProgressEngine::new(0.0, 10.0);
        let mut wd = WatchdogEngine::new(WatchdogConfig {
            progress_handle: Some(1),
            heartbeat_interval: 20.0,
            abort_poll_interval: 0.5,
            has_abort_check: true,
            has_on_beat: true,
            has_on_progress: true,
            idle_timeout: 0.0,
            silence_deadline: 900.0,
            started_at: 10.0,
            async_mode: false,
        });
        assert!(wd.should_start());
        let s1 = wd.step(15.0, false, Some(&p), None, None);
        assert_eq!(s1["stop"], false);
        assert_eq!(s1["fire_on_beat"], false);
        assert_eq!(s1["wait_s"], 0.5);

        let s2 = wd.step(30.0, false, Some(&p), None, None);
        assert_eq!(s2["fire_on_beat"], true);
        assert_eq!(s2["fire_on_progress"], true);

        wd.arm("stream_idle", Some(45.0), 30.0, Some(&mut p));
        let s3 = wd.step(75.0, false, Some(&p), None, None);
        assert_eq!(s3["stop"], true);
        assert_eq!(s3["terminal_reason"], "idle_timeout");
    }

    #[test]
    fn test_classify_error_and_retry_and_outcome() {
        let res = transport_classify_error(&TransportErrorInput {
            has_connect_timeout: true,
            cause_type: "ConnectTimeoutError".into(),
            base_url: "https://api.example.com".into(),
            ..Default::default()
        });
        assert_eq!(res["action"], "EndpointUnreachableError");

        let retry = transport_retry_plan(1, None, false, false, None, Some(0.5));
        assert_eq!(retry["action"], "retry");
        assert_eq!(retry["wait_s"], 6.5);

        let caller_bound =
            transport_retry_plan(0, None, false, false, Some("stream_silence"), Some(0.0));
        assert_eq!(caller_bound["action"], "reraise");

        let out = transport_stream_outcome_plan("premature_close");
        assert_eq!(out["failure_stage"], "midstream_close");
        assert_eq!(out["network_ok"], false);
    }

    #[test]
    fn test_egress_recovery_step() {
        let delay = egress_recovery_step(
            "delay",
            "https://example.com",
            10.0,
            12.0,
            30.0,
            false,
            false,
            Some(5.0),
        );
        assert_eq!(delay["action"], "sleep");
        assert_eq!(delay["delay_s"], 1.0);
        assert_eq!(delay["wait_status"]["kind"], "network_recovery");

        let rec = egress_recovery_step(
            "recovered",
            "https://example.com",
            10.0,
            13.0,
            30.0,
            false,
            true,
            None,
        );
        assert_eq!(rec["action"], "notify_recovered");
        assert_eq!(rec["wait_status"]["kind"], "network_recovered");
    }
}

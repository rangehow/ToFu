//! Replays the Python policy oracle's case table against the pure Rust
//! decision tables (`src/policy.rs`).
//!
//! Usage: `tofu-storage-policy [CASES.json]` (reads stdin without a path).
//! One JSON object is printed on stdout. The fixture and its expected
//! decisions are shared with `tests/storage/test_storage_policy_native_parity.py`,
//! which derives the expected values from the Python owners and fails on any
//! mismatch.

use std::io::Read;

use serde_json::{json, Map, Value};

use tofu_storage_client::policy::{
    self, AttemptDecision, AttemptFailure, AttemptKind, StorageServiceObservations,
};

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn optional_float(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn attempt_kind_of(value: &str) -> AttemptKind {
    match value {
        "command" => AttemptKind::Command,
        "maintenance" => AttemptKind::Maintenance,
        "metrics" => AttemptKind::Metrics,
        "health" => AttemptKind::Health,
        _ => AttemptKind::Query,
    }
}

fn effective_timeout(case: &Value) -> f64 {
    match optional_float(case, "deadline") {
        Some(deadline) => deadline.max(0.001),
        None => optional_float(case, "client_timeout").unwrap_or(5.0),
    }
}

fn failure(item: &Value) -> AttemptFailure<'_> {
    let code = text(item, "code");
    let retryable = item
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let retry_after_ms = item.get("retry_after_ms").and_then(Value::as_i64);
    if text(item, "origin") == "transport" {
        AttemptFailure::transport(code, retryable, retry_after_ms)
    } else {
        AttemptFailure::authority(
            code,
            retryable,
            retry_after_ms,
            item.get("request_not_dispatched")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    }
}

fn run_classic(case: &Value) -> Value {
    let kind = attempt_kind_of(text(case, "kind"));
    let read_attempts = case.get("attempts").and_then(Value::as_u64).unwrap_or(3) as u32;
    let attempt_limit = kind.attempt_limit(read_attempts);
    let mut remaining = policy::classic_stop_budget_seconds(effective_timeout(case), attempt_limit);
    let cancelled = case
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script = case.get("script").and_then(Value::as_array);
    let mut attempts = Vec::new();
    let mut slept = Vec::new();
    for index in 0..attempt_limit {
        attempts.push(index);
        let item = script.and_then(|items| items.get(index as usize));
        let Some(item) = item else {
            return json!({
                "name": text(case, "name"),
                "attempts": attempts,
                "slept": slept,
                "outcome": "ok",
            });
        };
        if text(item, "outcome") == "ok" {
            return json!({
                "name": text(case, "name"),
                "attempts": attempts,
                "slept": slept,
                "outcome": "ok",
            });
        }
        let failed = failure(item);
        match policy::decide_attempt(kind, failed, index, attempt_limit, remaining, cancelled) {
            AttemptDecision::Retry { delay_seconds, .. } => {
                slept.push(delay_seconds);
                remaining -= delay_seconds;
            }
            AttemptDecision::Stop(_) => {
                return json!({
                    "name": text(case, "name"),
                    "attempts": attempts,
                    "slept": slept,
                    "outcome": "error",
                    "code": failed.code,
                    "request_not_dispatched": failed.proved_not_dispatched(),
                });
            }
        }
    }
    // Unreachable: the final allowed attempt always stops as Exhausted.
    json!({
        "name": text(case, "name"),
        "attempts": attempts,
        "slept": slept,
        "outcome": "error",
        "code": "database_internal",
        "request_not_dispatched": false,
    })
}

fn run_transient(case: &Value) -> Value {
    let delays: Vec<f64> = case
        .get("delays")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_else(|| policy::DEFAULT_TRANSIENT_DELAYS_S.to_vec());
    let aborted = case
        .get("aborted_during_wait")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script: Vec<&str> = case
        .get("script")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut slept = Vec::new();
    for attempt in 0..policy::transient_retry_attempt_limit(&delays) {
        let outcome = script.get(attempt as usize).copied().unwrap_or("ok");
        match outcome {
            "ok" => {
                return json!({
                    "name": text(case, "name"),
                    "attempts": attempt + 1,
                    "slept": slept,
                    "outcome": "ok",
                });
            }
            "non_transient" => {
                return json!({
                    "name": text(case, "name"),
                    "attempts": attempt + 1,
                    "slept": slept,
                    "outcome": "error",
                    "code": "database_forbidden",
                });
            }
            _ => {}
        }
        match policy::transient_retry_backoff(attempt, &delays, aborted) {
            Some(delay) => slept.push(delay),
            None => {
                return json!({
                    "name": text(case, "name"),
                    "attempts": attempt + 1,
                    "slept": slept,
                    "outcome": "error",
                    "code": "database_timeout",
                });
            }
        }
    }
    // Unreachable: the final attempt has no backoff entry.
    json!({
        "name": text(case, "name"),
        "attempts": policy::transient_retry_attempt_limit(&delays),
        "slept": slept,
        "outcome": "error",
        "code": "database_internal",
    })
}

fn run_deadline(case: &Value) -> Value {
    let window = case.get("window").and_then(Value::as_u64).unwrap_or(64) as usize;
    let operation_limit = case
        .get("operation_limit")
        .and_then(Value::as_u64)
        .unwrap_or(64) as usize;
    let observations = StorageServiceObservations::with_limits(window, operation_limit);
    if let Some(items) = case.get("observations").and_then(Value::as_array) {
        for item in items {
            let repeat = item.get("repeat").and_then(Value::as_u64).unwrap_or(1);
            for _ in 0..repeat {
                observations.observe(
                    text(item, "kind"),
                    text(item, "operation"),
                    optional_float(item, "seconds").unwrap_or(0.0),
                );
            }
        }
    }
    let queries: Vec<Value> = case
        .get("queries")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|query| {
                    let kind = text(query, "kind");
                    let operation = text(query, "operation");
                    json!({
                        "estimate": observations.estimate(kind, operation),
                        "deadline": policy::storage_write_deadline(
                            &observations,
                            operation,
                            kind,
                            optional_float(query, "floor_seconds"),
                            optional_float(query, "ceiling_seconds"),
                        ),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({"name": text(case, "name"), "queries": queries})
}

fn v2_result(name: &str, attempts: &[u32], slept: &[f64], error: Option<(&str, bool)>) -> Value {
    match error {
        Some((code, not_dispatched)) => json!({
            "name": name,
            "attempts": attempts,
            "slept": slept,
            "outcome": "error",
            "code": code,
            "request_not_dispatched": not_dispatched,
        }),
        None => json!({
            "name": name,
            "attempts": attempts,
            "slept": slept,
            "outcome": "ok",
        }),
    }
}

fn run_v2(case: &Value) -> Value {
    let kind = attempt_kind_of(text(case, "kind"));
    let read_attempts = case.get("attempts").and_then(Value::as_u64).unwrap_or(3) as u32;
    let attempt_limit = kind.attempt_limit(read_attempts);
    let cancelled = case
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script = case.get("script").and_then(Value::as_array);
    let mut attempts = Vec::new();
    let mut slept = Vec::new();
    let mut attempt = 0u32;
    loop {
        attempts.push(attempt);
        let item = script.and_then(|items| items.get(attempt as usize));
        let Some(item) = item else {
            return v2_result(text(case, "name"), &attempts, &slept, None);
        };
        if text(item, "outcome") == "ok" {
            return v2_result(text(case, "name"), &attempts, &slept, None);
        }
        let code = text(item, "code");
        let not_dispatched = item
            .get("request_not_dispatched")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if cancelled {
            return v2_result(
                text(case, "name"),
                &attempts,
                &slept,
                Some((code, not_dispatched)),
            );
        }
        let retryable = item
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let connection_closed = item
            .get("connection_closed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let retry_classified = policy::transient_answer(code, retryable);
        let busy_command = kind == AttemptKind::Command && code == "database_busy";
        let replay_safe = kind.read_replay_safe()
            || (kind == AttemptKind::Command
                && policy::command_replay_safe(code, not_dispatched, connection_closed));
        if !retry_classified || !replay_safe {
            return v2_result(
                text(case, "name"),
                &attempts,
                &slept,
                Some((code, not_dispatched)),
            );
        }
        let cap = policy::attempt_cap(busy_command, attempt_limit);
        if attempt.saturating_add(1) >= cap {
            return v2_result(
                text(case, "name"),
                &attempts,
                &slept,
                Some((code, not_dispatched)),
            );
        }
        let hint = item
            .get("retry_after_ms")
            .and_then(Value::as_i64)
            .filter(|hint| *hint >= 0)
            .map(|hint| hint as u64);
        slept.push(policy::replay_delay_seconds(
            attempt,
            busy_command,
            not_dispatched,
            hint,
        ));
        attempt = attempt.saturating_add(1);
    }
}

fn run_live_authority(case: &Value) -> Value {
    let elapsed = optional_float(case, "elapsed").unwrap_or(f64::NAN);
    let pause = optional_float(case, "pause").unwrap_or(f64::NAN);
    json!({
        "name": text(case, "name"),
        "fits": policy::live_authority_retry_fits(elapsed, pause),
    })
}

fn results(cases: &Value, section: &str, run: fn(&Value) -> Value) -> Vec<Value> {
    cases
        .get(section)
        .and_then(Value::as_array)
        .map(|items| items.iter().map(run).collect())
        .unwrap_or_default()
}

fn main() {
    let input = match std::env::args().nth(1) {
        Some(path) => std::fs::read_to_string(&path).expect("read the policy fixture"),
        None => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .expect("read the policy fixture from stdin");
            text
        }
    };
    let cases: Value = serde_json::from_str(&input).expect("policy fixture is JSON");
    let mut output = Map::new();
    output.insert(
        "classic_retry".to_owned(),
        Value::Array(results(&cases, "classic_retry", run_classic)),
    );
    output.insert(
        "transient_retry".to_owned(),
        Value::Array(results(&cases, "transient_retry", run_transient)),
    );
    output.insert(
        "v2_retry".to_owned(),
        Value::Array(results(&cases, "v2_retry", run_v2)),
    );
    output.insert(
        "live_authority".to_owned(),
        Value::Array(results(&cases, "live_authority", run_live_authority)),
    );
    output.insert(
        "deadline".to_owned(),
        Value::Array(results(&cases, "deadline", run_deadline)),
    );
    println!(
        "{}",
        serde_json::to_string(&Value::Object(output)).expect("serialize policy decisions")
    );
}

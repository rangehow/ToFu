//! Leveled, single-line JSON diagnostics for engine-internal events.
//!
//! The engine deliberately ships no logging framework: the host application
//! owns log policy (rotation, redaction, flood control) and inherits the
//! daemon's stderr. What the engine owes that pipeline is structure — every
//! operational line is exactly one JSON object with the fixed shape
//! `{"source":"tofu-db","timestamp":...,"level":...,"target":...,"message":...}`
//! so it can be routed and filtered without parsing free text. `timestamp`
//! is the wall-clock emit instant in RFC 3339 UTC with milliseconds, the
//! incident index's `timestamp` form, so a raw console line correlates with
//! application logs; a duration record (`authority_hold`, a lifecycle
//! `state=done`) is emitted when its interval ends. CLI contract output
//! (key=value / JSON payloads) still goes to stdout, and the
//! TOFU_DB_FSYNC_STATS shutdown dump stays human-oriented because it is only
//! emitted on explicit operator opt-in.

use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn error(target: &str, message: &str) {
    emit("error", target, message);
}

pub fn warn(target: &str, message: &str) {
    emit("warn", target, message);
}

pub fn info(target: &str, message: &str) {
    emit("info", target, message);
}

/// One-shot boot/stop diagnostics; errors retain their original type and value.
pub(crate) fn lifecycle_step<T>(
    target: &str,
    step: &str,
    operation: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let started = std::time::Instant::now();
    info(target, &format!("step={step} state=start"));
    let result = operation();
    let state = if result.is_ok() { "done" } else { "failed" };
    info(
        target,
        &format!(
            "step={step} state={state} elapsed_ms={}",
            started.elapsed().as_millis()
        ),
    );
    result
}

fn emit(level: &str, target: &str, message: &str) {
    #[cfg(test)]
    test_capture::record(level, target, message);
    eprintln!("{}", record(SystemTime::now(), level, target, message));
}

#[cfg(test)]
#[path = "engine_log_test_support.rs"]
pub(crate) mod test_capture;

fn record(now: SystemTime, level: &str, target: &str, message: &str) -> String {
    json!({
        "source": "tofu-db",
        "timestamp": rfc3339_utc_millis(now),
        "level": level,
        "target": target,
        "message": message,
    })
    .to_string()
}

/// `YYYY-MM-DDTHH:MM:SS.mmm+00:00`; a clock set before 1970 still formats.
fn rfc3339_utc_millis(now: SystemTime) -> String {
    let millis = match now.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    };
    let (year, month, day) = civil_from_days(millis.div_euclid(86_400_000));
    let millis_of_day = millis.rem_euclid(86_400_000);
    let seconds = millis_of_day / 1_000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}+00:00",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60,
        millis_of_day % 1_000,
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let (year, month, day) = tofu_bytes_util::civil::civil_from_days(days);
    (year, i64::from(month), i64::from(day))
}

#[cfg(test)]
#[path = "engine_log_tests.rs"]
mod tests;

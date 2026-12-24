//! Structured dispatch-record emission on the durable lead-audit stream.
//!
//! Responsibility: name the `kind` constants and append scheduler,
//! watchdog-review, and coordinator-wake records documented in
//! `docs/LOGGING.md` ("Durable lead-audit stream") through the single
//! lead-audit owner (`tofu_process_identity::lead_audit::record`).
//!
//! Invariants:
//! - Best effort: a failed append never alters the observed operation.
//! - Field names are the correlation contract; never interpolate payloads,
//!   prompts, or secrets.

use serde_json::{Map, Value};
use std::path::Path;

/// One record per due scheduler task processed by the 15 s sweep.
pub(crate) const SCHEDULER_TASK_KIND: &str = "scheduler.task";
/// One record per idle project board included in a Watchdog review brief.
pub(crate) const WATCHDOG_REVIEW_KIND: &str = "watchdog.review";
/// One record per coordinator wake attempt.
pub(crate) const COORDINATOR_WAKE_KIND: &str = "coordinator.wake";

pub(crate) fn record(logs_dir: &Path, kind: &str, fields: &Map<String, Value>) {
    let _ = tofu_process_identity::lead_audit::record(kind, fields, logs_dir);
}

pub(crate) fn record_coordinator_wake(
    logs_dir: &Path,
    owner: i64,
    project: &str,
    target_conv: &str,
    wake_key: &str,
    outcome: &str,
    reason: &str,
    error: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("owner".into(), Value::from(owner));
    fields.insert("projectPath".into(), Value::String(project.to_owned()));
    fields.insert("targetConv".into(), Value::String(target_conv.to_owned()));
    fields.insert("wakeKey".into(), Value::String(wake_key.to_owned()));
    fields.insert("outcome".into(), Value::String(outcome.to_owned()));
    fields.insert("reason".into(), Value::String(reason.to_owned()));
    if let Some(error) = error {
        fields.insert("error".into(), Value::String(error.to_owned()));
    }
    record(logs_dir, COORDINATOR_WAKE_KIND, &fields);
}

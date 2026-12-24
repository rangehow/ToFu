//! Browser restart submission and status through the managed worker's loopback supervisor.

use super::{
    http_client::request_bytes, now_seconds, update_json_file_atomic, JsonFileError, NativeRoutes,
};
use serde_json::{json, Value};
use std::path::Path;

const SUPERVISOR_TIMEOUT_SECONDS: u64 = 4;
const SUPERVISOR_RESPONSE_LIMIT: usize = 64 * 1024;
const SOURCE: &str = "application-restart";
const SHUTDOWN_SOURCE: &str = "application-shutdown";

pub(super) enum ApprovalError {
    Missing,
    Unavailable,
}

fn update_approval<T>(
    path: &Path,
    id: &str,
    update: impl FnOnce(&mut Value) -> Result<T, ApprovalError>,
) -> Result<T, ApprovalError> {
    update_json_file_atomic(path, json!({"records": []}), true, |mut document| {
        let record = document["records"]
            .as_array_mut()
            .ok_or(ApprovalError::Unavailable)?
            .iter_mut()
            .find(|record| record["id"] == id)
            .ok_or(ApprovalError::Missing)?;
        let result = update(record)?;
        Ok((Some(document), result))
    })
    .map_err(|error| match error {
        JsonFileError::Mutator(error) => error,
        _ => ApprovalError::Unavailable,
    })
}

fn requested_at_field(action: &str) -> &'static str {
    if action == "shutdown" {
        "shutdown_requested_at"
    } else {
        "restart_requested_at"
    }
}

pub(super) fn claim(path: &Path, id: &str, action: &str) -> Result<f64, ApprovalError> {
    update_approval(path, id, |record| {
        let requested_at = now_seconds();
        if record["action"] != action
            || record["status"] != "approved"
            || record["decided_by"] != "ui"
            || !record["expires_at"]
                .as_f64()
                .is_some_and(|expires| expires >= requested_at)
        {
            return Err(ApprovalError::Missing);
        }
        record["status"] = json!("consumed");
        record["consumed_at"] = json!(requested_at);
        record[requested_at_field(action)] = json!(requested_at);
        record["previousBootId"] = json!(super::non_v4::boot_id());
        Ok(requested_at)
    })
}

pub(super) fn release(
    path: &Path,
    id: &str,
    action: &str,
    requested_at: f64,
) -> Result<(), ApprovalError> {
    let ts_field = requested_at_field(action);
    update_approval(path, id, |record| {
        if record[ts_field].as_f64() != Some(requested_at) || record["status"] != "consumed" {
            return Err(ApprovalError::Missing);
        }
        let record = record.as_object_mut().ok_or(ApprovalError::Unavailable)?;
        record.insert("status".to_owned(), json!("approved"));
        record.remove("consumed_at");
        record.remove(ts_field);
        record.remove("previousBootId");
        Ok(())
    })
}

pub(super) enum Submission {
    Accepted,
    Refused(String),
    Unknown,
}

pub(super) async fn submit(port: u16, project: &Path, requested_at: f64) -> Submission {
    let url = format!("http://127.0.0.1:{port}/restart-deferred");
    let body = json!({
        "projectPath": project,
        "source": SOURCE,
        "requestedAt": requested_at,
    });
    let response = request_bytes(
        "POST",
        &url,
        &[("content-type".to_owned(), "application/json".to_owned())],
        Some(body.to_string().into_bytes()),
        SUPERVISOR_TIMEOUT_SECONDS,
        false,
        SUPERVISOR_RESPONSE_LIMIT,
    )
    .await;
    let Ok(response) = response else {
        return Submission::Unknown;
    };
    let body: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    if response.status == 202 && body["accepted"] == true {
        Submission::Accepted
    } else if response.status >= 400 {
        Submission::Refused(
            body["message"]
                .as_str()
                .or_else(|| body["error"].as_str())
                .unwrap_or("The lifecycle manager refused to schedule the restart.")
                .to_owned(),
        )
    } else {
        Submission::Unknown
    }
}

pub(super) async fn submit_shutdown(port: u16, project: &Path) -> Submission {
    let url = format!("http://127.0.0.1:{port}/stop");
    let body = json!({
        "projectPath": project,
        "source": SHUTDOWN_SOURCE,
    });
    let response = request_bytes(
        "POST",
        &url,
        &[("content-type".to_owned(), "application/json".to_owned())],
        Some(body.to_string().into_bytes()),
        SUPERVISOR_TIMEOUT_SECONDS,
        false,
        SUPERVISOR_RESPONSE_LIMIT,
    )
    .await;
    let Ok(response) = response else {
        return Submission::Unknown;
    };
    let body: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    if matches!(response.status, 200 | 202) && (body["ok"] == true || body["accepted"] == true) {
        Submission::Accepted
    } else if response.status >= 400 {
        Submission::Refused(
            body["message"]
                .as_str()
                .or_else(|| body["error"].as_str())
                .unwrap_or("The lifecycle manager refused to stop the server.")
                .to_owned(),
        )
    } else {
        Submission::Unknown
    }
}

fn matches_requested(entry: &Value, requested_at: f64) -> bool {
    entry["source"] == SOURCE
        && entry["requestedAt"]
            .as_f64()
            .is_some_and(|recorded| (recorded - requested_at).abs() < 0.000_001)
}

fn is_newer_restart(entry: &Value, requested_at: f64) -> bool {
    entry.is_object()
        && entry["requestedAt"]
            .as_f64()
            .is_some_and(|recorded| recorded > requested_at + 0.001)
}

fn apply_live_progress(record: &mut Value, progress: &Value, superseded: bool) {
    let mut projected = progress.clone();
    if superseded {
        if let Some(obj) = projected.as_object_mut() {
            obj.insert("superseded".to_owned(), Value::Bool(true));
        }
    }
    if let Some(prep) = progress.get("preparation").filter(|v| v.is_object()) {
        record["preparation"] = prep.clone();
    }
    if !superseded
        && matches!(
            progress.get("outcome").and_then(Value::as_str),
            Some("refused" | "cancelled")
        )
    {
        let failure = progress
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                progress
                    .get("detail")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("The lifecycle manager refused the restart.");
        record["restartFailure"] = Value::String(failure.to_owned());
    }
    record["restartProgress"] = projected;
}

fn project_last_restart_fallback(last_restart: &Value, superseded: bool) -> Value {
    let outcome = last_restart
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("started");
    let stage =
        last_restart
            .get("stage")
            .and_then(Value::as_str)
            .unwrap_or(if outcome == "spawned" {
                "starting_worker"
            } else {
                "building_server"
            });
    let message = last_restart
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let started_at = last_restart
        .get("startedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let settled_at = last_restart.get("settledAt").and_then(Value::as_f64);
    let end_s = settled_at.unwrap_or_else(now_seconds);
    let elapsed_seconds = if started_at > 0.0 {
        (end_s - started_at).max(0.0) as u64
    } else {
        0
    };
    let mut out = json!({
        "source": last_restart.get("source").cloned().unwrap_or(Value::Null),
        "requestedAt": last_restart.get("requestedAt").cloned().unwrap_or(Value::Null),
        "startedAt": started_at,
        "updatedAt": settled_at.unwrap_or_else(now_seconds),
        "settledAt": settled_at,
        "elapsedSeconds": elapsed_seconds,
        "outcome": outcome,
        "stage": stage,
        "detail": message,
        "message": message,
        "workerPid": last_restart.get("workerPid").cloned().unwrap_or(Value::Null),
    });
    if let Some(prep) = last_restart.get("preparation").filter(|v| v.is_object()) {
        out["preparation"] = prep.clone();
    }
    if superseded {
        out["superseded"] = Value::Bool(true);
    }
    out
}

async fn fetch_supervisor_json(url: &str) -> Option<Value> {
    let response = request_bytes(
        "GET",
        url,
        &[],
        None,
        SUPERVISOR_TIMEOUT_SECONDS,
        false,
        SUPERVISOR_RESPONSE_LIMIT,
    )
    .await
    .ok()?;
    if response.status != 200 {
        return None;
    }
    serde_json::from_slice::<Value>(&response.body).ok()
}

pub(super) async fn project_outcome(routes: &NativeRoutes, record: &mut Value) {
    let (Some(port), Some(requested_at)) = (
        routes.restart_supervisor_port(),
        record["restart_requested_at"].as_f64(),
    ) else {
        return;
    };
    let project_path = routes.project_root().to_string_lossy().into_owned();

    // Query the lock-free `/restart-status` endpoint first so live build,
    // preflight, stop, and spawn stages relay immediately even while the
    // manager holds its inner lifecycle lock during worker cutover.
    let mut live_url = url::Url::parse(&format!("http://127.0.0.1:{port}/restart-status"))
        .expect("loopback manager endpoint");
    live_url
        .query_pairs_mut()
        .append_pair("projectPath", &project_path);
    if let Some(live_payload) = fetch_supervisor_json(live_url.as_str()).await {
        let progress = &live_payload["restartProgress"];
        if progress.is_object() {
            if matches_requested(progress, requested_at) {
                apply_live_progress(record, progress, false);
                return;
            }
            if is_newer_restart(progress, requested_at) {
                apply_live_progress(record, progress, true);
                return;
            }
        }
    }

    let mut status_url = url::Url::parse(&format!("http://127.0.0.1:{port}/status"))
        .expect("loopback manager endpoint");
    status_url
        .query_pairs_mut()
        .append_pair("projectPath", &project_path)
        .append_pair("probe", "0");
    let Some(status) = fetch_supervisor_json(status_url.as_str()).await else {
        return;
    };
    let progress = &status["restartProgress"];
    if progress.is_object() {
        if matches_requested(progress, requested_at) {
            apply_live_progress(record, progress, false);
            return;
        }
        if is_newer_restart(progress, requested_at) {
            apply_live_progress(record, progress, true);
            return;
        }
    }
    let restart = &status["lastRestart"];
    if matches_requested(restart, requested_at) {
        let fallback = project_last_restart_fallback(restart, false);
        apply_live_progress(record, &fallback, false);
        if restart["outcome"] == "refused" {
            record["restartFailure"] = restart["message"].clone();
        } else if restart["outcome"] == "started" {
            if let Some(preparation) = restart
                .get("preparation")
                .filter(|value| value.is_object() && value["phase"].is_string())
            {
                record["preparation"] = preparation.clone();
            } else {
                let now_ts = now_seconds();
                let elapsed = restart["startedAt"]
                    .as_f64()
                    .map(|started| (now_ts - started).max(0.0) as u64)
                    .unwrap_or(0);
                record["preparation"] = json!({
                    "phase": "checking",
                    "elapsedSeconds": elapsed,
                    "updatedAt": now_ts,
                });
            }
        }
    } else if is_newer_restart(restart, requested_at) {
        let fallback = project_last_restart_fallback(restart, true);
        apply_live_progress(record, &fallback, true);
    }
}

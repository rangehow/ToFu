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

pub(super) async fn project_outcome(routes: &NativeRoutes, record: &mut Value) {
    let (Some(port), Some(requested_at)) = (
        routes.restart_supervisor_port(),
        record["restart_requested_at"].as_f64(),
    ) else {
        return;
    };
    let mut url = url::Url::parse(&format!("http://127.0.0.1:{port}/status"))
        .expect("loopback manager endpoint");
    url.query_pairs_mut()
        .append_pair("projectPath", &routes.project_root().to_string_lossy())
        .append_pair("probe", "0");
    let Ok(response) = request_bytes(
        "GET",
        url.as_str(),
        &[],
        None,
        SUPERVISOR_TIMEOUT_SECONDS,
        false,
        SUPERVISOR_RESPONSE_LIMIT,
    )
    .await
    else {
        return;
    };
    let Ok(status) = serde_json::from_slice::<Value>(&response.body) else {
        return;
    };
    let restart = &status["lastRestart"];
    if restart["source"] == SOURCE
        && restart["requestedAt"]
            .as_f64()
            .is_some_and(|recorded| (recorded - requested_at).abs() < 0.000001)
    {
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
    }
}

//! Submit, inspect and cancel owner-bound scripted historical replay jobs.

pub(super) mod provider_snapshot;

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use tofu_api_contracts::generated_api_v1::{TradingActiveReplayJob, TradingActiveReplayJobStatus};
use tofu_storage_client::contract::canonical_trading_run_id;
use tofu_storage_client::trading_replay_job as replay_job;

use super::execution::DurableJobAvailability;
use super::trading::{require_trading_owner, ReadError};
use super::trading_price_snapshots::PRICE_SNAPSHOT_ID;
use super::trading_replays;
use super::{
    now_millis, parse_json_body, percent_decode_segment, random_hex, tenant_id_str, v4_bad_request,
    v4_forbidden, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};

const SUBMIT: &str = "/api/v4/trading/replays";
const ACTIVE: &str = "/api/v4/trading/replay-jobs";
const JOB_PREFIX: &str = "/api/v4/trading/replay-jobs/";
const SCENARIO_FIELDS: &[&str] = &[
    "run_id",
    "config",
    "bars",
    "archive_symbols",
    "provider_assets",
    PRICE_SNAPSHOT_ID,
    "decisions",
    "zero_cost",
    "fee_schedules",
];

enum Route<'a> {
    Submit,
    Active,
    Inspect(&'a str),
    Cancel(&'a str),
}

fn route<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    if *method == Method::POST && path == SUBMIT {
        return Some(Route::Submit);
    }
    if path == ACTIVE && matches!(*method, Method::GET | Method::HEAD) {
        return Some(Route::Active);
    }
    let mut segments = path.strip_prefix(JOB_PREFIX)?.split('/');
    let run_id = segments.next().filter(|id| !id.is_empty())?;
    match (method, segments.next(), segments.next()) {
        (&Method::GET | &Method::HEAD, None, None) => Some(Route::Inspect(run_id)),
        (&Method::POST, Some("cancel"), None) => Some(Route::Cancel(run_id)),
        _ => None,
    }
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(route(method, path), Some(Route::Submit | Route::Cancel(_)))
}

pub(super) enum JobError {
    Integrity,
    NotFound,
    Conflict,
    Unavailable,
    ProviderUnavailable,
    ProviderIntegrity,
    ProviderUnsupported,
    ProviderEmpty,
    SnapshotNotFound,
    SnapshotNotReady,
    SnapshotDates,
    Storage(RouteStorageError),
}

impl JobError {
    pub(super) fn provider_problem(
        &self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Option<Response<BoxBody>> {
        let (status, code, detail) = match self {
            Self::ProviderUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "trading_provider_unavailable",
                "The market history provider is unavailable",
            ),
            Self::ProviderIntegrity => (
                StatusCode::BAD_GATEWAY,
                "trading_provider_history_invalid",
                "The provider returned incomplete or invalid historical bars",
            ),
            Self::ProviderUnsupported => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "trading_provider_instrument_unsupported",
                "The selected exchange code has no supported listed instrument in the catalogue",
            ),
            Self::ProviderEmpty => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "trading_provider_history_empty",
                "At least one selected security has no trading bars in the requested dates",
            ),
            _ => return None,
        };
        Some(v4_problem_with_code(
            method, status, code, detail, path, request_id,
        ))
    }
}

impl From<RouteStorageError> for JobError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

#[inline(never)]
pub(super) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = route(method, path)?;
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let tenant = routes
        .store
        .bound_tenant_id()
        .map(|tenant| tenant.to_string())
        .unwrap_or_default();
    let actor_tenant = tenant_id_str(principal);
    if !actor_tenant.is_empty() && actor_tenant != tenant {
        return Some(v4_forbidden(
            method,
            "Trading job is outside the configured tenant",
            path,
            request_id,
        ));
    }
    let (status, result) = match route {
        Route::Submit => {
            let Some((run, task_payload)) = read_submission(headers, body) else {
                return Some(v4_bad_request(
                    method,
                    "Invalid historical scenario",
                    path,
                    request_id,
                ));
            };
            (
                StatusCode::ACCEPTED,
                submit(routes, owner, &tenant, &run, task_payload).await,
            )
        }
        Route::Active => (StatusCode::OK, active_jobs(routes, owner).await),
        Route::Inspect(raw) | Route::Cancel(raw) => {
            let Some(run) =
                percent_decode_segment(raw).and_then(|run| canonical_trading_run_id(&run))
            else {
                return Some(v4_bad_request(
                    method,
                    "Invalid historical replay ID",
                    path,
                    request_id,
                ));
            };
            let owner_job = OwnedJob::new(owner, &tenant, &run);
            let result = if *method == Method::POST {
                request_cancellation(routes, &owner_job).await
            } else {
                inspect_job(routes, &owner_job).await
            };
            (StatusCode::OK, result)
        }
    };
    Some(match result {
        Ok(data) => v4_json_response(method, status, &data, request_id),
        Err(JobError::NotFound) => {
            v4_not_found(method, "Historical replay job not found", path, request_id)
        }
        Err(JobError::Storage(error)) => v4_storage_problem(method, &error, path, request_id, true),
        Err(JobError::Integrity) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_replay_job_integrity",
            "The storage authority returned an invalid replay job",
            path,
            request_id,
        ),
        Err(JobError::Conflict) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "trading_replay_inputs_changed",
            "This replay ID already has different scenario inputs",
            path,
            request_id,
        ),
        Err(
            error @ (JobError::ProviderUnavailable
            | JobError::ProviderIntegrity
            | JobError::ProviderUnsupported
            | JobError::ProviderEmpty),
        ) => error
            .provider_problem(method, path, request_id)
            .expect("provider error"),
        Err(JobError::SnapshotNotFound) => {
            v4_not_found(method, "Price snapshot not found", path, request_id)
        }
        Err(JobError::SnapshotNotReady) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "trading_price_snapshot_pending",
            "The price snapshot still has pending series",
            path,
            request_id,
        ),
        Err(JobError::SnapshotDates) => v4_problem_with_code(
            method,
            StatusCode::UNPROCESSABLE_ENTITY,
            "trading_price_snapshot_dates_mismatch",
            "The scenario dates must match the price snapshot",
            path,
            request_id,
        ),
        Err(JobError::Unavailable) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "trading_replay_worker_unavailable",
            "The configured resident cannot run historical replay jobs",
            path,
            request_id,
        ),
    })
}

async fn active_jobs(routes: &NativeRoutes, owner: u64) -> Result<Value, JobError> {
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("task_kinds".into(), json!([replay_job::kind()])),
    ]);
    let response = routes.query("worker_job.active.list", payload).await?;
    let rows = response.as_array().ok_or(JobError::Integrity)?;
    let mut jobs = Vec::with_capacity(rows.len());
    let mut runs = BTreeSet::new();
    for row in rows {
        if row["userId"].as_u64() != Some(owner) || row["taskKind"] != replay_job::kind() {
            return Err(JobError::Integrity);
        }
        let run = row["taskId"]
            .as_str()
            .and_then(|task| replay_job::run_for_task(owner, task))
            .ok_or(JobError::Integrity)?;
        if !runs.insert(run) {
            return Err(JobError::Integrity);
        }
        let created_at_ms = row["createdAtMs"]
            .as_i64()
            .filter(|timestamp| *timestamp >= 0)
            .ok_or(JobError::Integrity)?;
        let status = match row["status"].as_str() {
            Some("queued" | "suspended") => TradingActiveReplayJobStatus::Queued,
            Some("running") => TradingActiveReplayJobStatus::Running,
            _ => return Err(JobError::Integrity),
        };
        jobs.push(TradingActiveReplayJob {
            run_id: run.into(),
            status,
            created_at_ms,
        });
    }
    jobs.sort_unstable_by(|left, right| {
        (right.created_at_ms, &right.run_id).cmp(&(left.created_at_ms, &left.run_id))
    });
    Ok(json!({"jobs":jobs}))
}

fn read_submission(headers: &HeaderMap, body: &[u8]) -> Option<(String, Value)> {
    let mut fields = parse_json_body(body, headers, false, true, Some(SCENARIO_FIELDS)).ok()?;
    // Both entry points interpret an explicit null market source as absent.
    // Store the same durable input for omitted and explicit null fields.
    for field in [
        "bars",
        "archive_symbols",
        "provider_assets",
        PRICE_SNAPSHOT_ID,
    ] {
        if fields.get(field).is_some_and(Value::is_null) {
            fields.remove(field);
        }
    }
    if let Some(id) = fields.get_mut(PRICE_SNAPSHOT_ID) {
        *id = json!(canonical_trading_run_id(id.as_str()?)?);
    }
    let provider = match (
        fields.get("bars"),
        fields.get("archive_symbols"),
        fields.get("provider_assets"),
        fields.get(PRICE_SNAPSHOT_ID),
    ) {
        (Some(Value::Array(_)), None, None, None) | (None, Some(Value::Array(_)), None, None) => {
            false
        }
        (None, None, Some(Value::Array(_)), None) => true,
        (None, None, None, Some(Value::String(_))) => false,
        _ => return None,
    };
    let (run, task) = replay_job::payload(fields)?;
    if !task["scenario"]["config"].is_object()
        || (provider && !provider_snapshot::valid(&task["scenario"]))
    {
        return None;
    }
    Some((run, task))
}

struct OwnedJob<'a> {
    owner: u64,
    tenant: &'a str,
    run: &'a str,
    task: String,
}

impl<'a> OwnedJob<'a> {
    fn new(owner: u64, tenant: &'a str, run: &'a str) -> Self {
        let task = replay_job::task_id(owner, run).expect("authenticated owner and parsed run ID");
        Self {
            owner,
            tenant,
            run,
            task,
        }
    }

    fn selector(&self) -> Map<String, Value> {
        Map::from_iter([
            ("user_id".into(), json!(self.owner)),
            ("task_id".into(), json!(self.task)),
        ])
    }

    fn project(&self, job: &Value) -> Result<Value, JobError> {
        if job.is_null() {
            return Err(JobError::NotFound);
        }
        replay_job::owned_payload(job, self.owner, self.tenant, &self.task)
            .ok_or(JobError::Integrity)?;
        let status = match job["status"].as_str() {
            Some("queued" | "suspended") => "queued",
            Some("running") => "running",
            Some("succeeded") => "complete",
            Some("failed") => "failed",
            Some("cancelled") => "cancelled",
            _ => return Err(JobError::Integrity),
        };
        let cancel_requested = job["cancelRequestedAtMs"]
            .as_u64()
            .ok_or(JobError::Integrity)?
            > 0;
        Ok(json!({"run_id":self.run, "status":status, "cancel_requested":cancel_requested}))
    }
}

async fn get_job(routes: &NativeRoutes, job: &OwnedJob<'_>) -> Result<Value, JobError> {
    routes
        .query("worker_job.get", job.selector())
        .await
        .map_err(Into::into)
}

async fn inspect_job(routes: &NativeRoutes, job: &OwnedJob<'_>) -> Result<Value, JobError> {
    let mut view = job.project(&get_job(routes, job).await?)?;
    if view["status"] == "cancelled" {
        let available = trading_replays::has_report(routes, job.owner, job.run)
            .await
            .map_err(|error| match error {
                ReadError::Storage(error) => JobError::Storage(error),
                ReadError::InvalidReceipt => JobError::Integrity,
            })?;
        view["report_available"] = Value::Bool(available);
    }
    Ok(view)
}

async fn submit(
    routes: &NativeRoutes,
    owner: u64,
    tenant: &str,
    run: &str,
    task_payload: Value,
) -> Result<Value, JobError> {
    let job = OwnedJob::new(owner, tenant, run);
    let existing = get_job(routes, &job).await?;
    if !existing.is_null() {
        let accepted = job.project(&existing)?;
        return if provider_snapshot::matches_request(&existing["payload"], &task_payload) {
            Ok(accepted)
        } else {
            Err(JobError::Conflict)
        };
    }
    let port = routes
        .task_execution()
        .cloned()
        .ok_or(JobError::Unavailable)?;
    let owner_id = i64::try_from(owner).map_err(|_| JobError::Integrity)?;
    let available =
        crate::spawn_blocking(move || port.trading_replay_worker_availability(owner_id))
            .await
            .map_err(|_| JobError::Unavailable)?;
    if available != DurableJobAvailability::Available {
        return Err(JobError::Unavailable);
    }
    let snapshot = provider_snapshot::resolve(routes, owner, task_payload.clone()).await?;
    let mut payload = job.selector();
    payload.extend([
        ("tenant_id".into(), json!(job.tenant)),
        ("task_kind".into(), json!(replay_job::kind())),
        ("idempotency_key".into(), json!(job.task)),
        ("now_ms".into(), json!(now_millis())),
        ("payload".into(), snapshot),
    ]);
    let nonce = random_hex(16).map_err(|_| JobError::Unavailable)?;
    let receipt = routes
        .command(
            "worker_job.enqueue",
            payload,
            Some(format!("trading-submit:{nonce}")),
        )
        .await;
    let accepted = match receipt {
        Ok(mut receipt) if receipt["job"].is_object() => receipt["job"].take(),
        Ok(_) => return Err(JobError::Integrity),
        Err(error) if error.code == "database_conflict" => {
            let existing = get_job(routes, &job).await?;
            if existing.is_null() {
                return Err(error.into());
            }
            existing
        }
        Err(error) => return Err(error.into()),
    };
    let view = job.project(&accepted)?;
    if !provider_snapshot::matches_request(&accepted["payload"], &task_payload) {
        return Err(JobError::Conflict);
    }
    Ok(view)
}

async fn request_cancellation(
    routes: &NativeRoutes,
    job: &OwnedJob<'_>,
) -> Result<Value, JobError> {
    job.project(&get_job(routes, job).await?)?;
    let mut payload = job.selector();
    payload.extend([
        ("now_ms".into(), json!(now_millis())),
        ("reason".into(), json!("user_abort")),
    ]);
    let nonce = random_hex(16).map_err(|_| JobError::Unavailable)?;
    let receipt = routes
        .command(
            "worker_job.request_cancel",
            payload,
            Some(format!("trading-cancel:{nonce}")),
        )
        .await?;
    job.project(&receipt["job"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_market_sources_share_the_same_durable_input_as_omission() {
        let headers = HeaderMap::from_iter([(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        )]);
        let mut scenario = json!({
            "run_id":"00000000-0000-0000-0000-000000000019",
            "config":{},"archive_symbols":["FUND"],
        });
        let parse = |value: &Value| read_submission(&headers, value.to_string().as_bytes());
        let original = parse(&scenario).unwrap();
        scenario["bars"] = Value::Null;
        assert_eq!(parse(&scenario), Some(original));
        scenario["bars"] = json!([{"symbol":"FUND"}]);
        assert!(parse(&scenario).is_none());
        scenario["archive_symbols"] = Value::Null;
        assert!(parse(&scenario).is_some());
        scenario["bars"] = Value::Null;
        assert!(parse(&scenario).is_none());
    }
}

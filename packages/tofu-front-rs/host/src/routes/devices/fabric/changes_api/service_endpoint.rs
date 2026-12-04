//! Probe and switch an externally prepared service endpoint after approval.
//! The exact CAS candidate is saved before publishing, including for rollback.

use super::{
    build_inventory, load_config, read_change, response, write_change, write_config_command,
    NativeRoutes, ReviewRequest, RouteStorageError,
};
use crate::routes::{v4_bad_request, v4_not_found, v4_problem_with_code, v4_storage_problem};
use crate::BoxBody;
use http::{Response, StatusCode};
use serde_json::{Map, Value};
use tofu_resource_fabric::{
    changes::{ChangeIntent, ChangeRecord, ServiceEndpointChange, Settlement},
    service_cutover::{readiness_url, ServiceCutover, ServiceTarget},
};

enum Failure {
    Refused(String),
    Storage(RouteStorageError),
    Unavailable,
    Unready(StatusCode),
    Missing,
}

impl From<RouteStorageError> for Failure {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) async fn confirm(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    approver: &str,
    record: ChangeRecord,
    version: i64,
) -> Response<BoxBody> {
    let ReviewRequest {
        method,
        path,
        request_id,
    } = *request;
    match settle(routes, approver, record, version).await {
        Ok(record) => response(method, path, request_id, &record, true, StatusCode::OK),
        Err(Failure::Refused(message)) => v4_bad_request(method, &message, path, request_id),
        Err(Failure::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(Failure::Missing) => {
            v4_not_found(method, "Resource change not found.", path, request_id)
        }
        Err(Failure::Unavailable) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "service_probe_unavailable",
            "The service readiness check could not reach the approved address.",
            path,
            request_id,
        ),
        Err(Failure::Unready(status)) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "service_not_ready",
            &format!("The approved readiness endpoint returned HTTP {status}."),
            path,
            request_id,
        ),
    }
}

async fn probe(routes: &NativeRoutes, owner: u64, target: &ServiceTarget) -> Result<(), Failure> {
    let url = readiness_url(&target.endpoint, Some(&target.readiness)).map_err(Failure::Refused)?;
    let transport = routes
        .resource_endpoint_probe
        .as_ref()
        .ok_or(Failure::Unavailable)?;
    let status = transport
        .status(owner, url.as_str())
        .await
        .map_err(|_| Failure::Unavailable)?;
    if !status.is_success() {
        return Err(Failure::Unready(status));
    }
    Ok(())
}

async fn plan(
    routes: &NativeRoutes,
    record: &ChangeRecord,
    config: &Map<String, Value>,
) -> Result<ServiceCutover, Failure> {
    match &record.intent {
        ChangeIntent::MoveService {
            service_id,
            endpoint,
            health_endpoint,
        } => {
            let target = ServiceTarget::new(endpoint, health_endpoint.as_deref())
                .map_err(Failure::Refused)?;
            ServiceCutover::plan(config, service_id, target).map_err(Failure::Refused)
        }
        ChangeIntent::RollbackService {
            change_id,
            health_endpoint,
        } => {
            let (original, _) = read_change(routes, record.owner, change_id)
                .await?
                .ok_or(Failure::Missing)?;
            let mut reverse = match (original.intent, original.settlement) {
                (
                    ChangeIntent::MoveService { .. },
                    Settlement::ServiceEndpoint {
                        change: ServiceEndpointChange::Applied { cutover, .. },
                    },
                ) => cutover.reverse(),
                _ => {
                    return Err(Failure::Refused(
                        "Choose an applied service cutover to roll back.".into(),
                    ))
                }
            };
            if let Some(health) = health_endpoint {
                reverse.after = ServiceTarget::new(&reverse.after.endpoint, Some(health))
                    .map_err(Failure::Refused)?;
            }
            Ok(reverse)
        }
        _ => Err(Failure::Refused(
            "Invalid service endpoint change intent.".into(),
        )),
    }
}

async fn persist(
    routes: &NativeRoutes,
    record: &mut ChangeRecord,
    version: i64,
) -> Result<i64, Failure> {
    match write_change(routes, record, version).await {
        Ok(next) => Ok(next),
        Err(error) if error.code == "database_conflict" => {
            let (current, next) = read_change(routes, record.owner, &record.id)
                .await?
                .ok_or(Failure::Missing)?;
            *record = current;
            Ok(next)
        }
        Err(error) => Err(error.into()),
    }
}

async fn settle(
    routes: &NativeRoutes,
    approver: &str,
    mut record: ChangeRecord,
    mut version: i64,
) -> Result<ChangeRecord, Failure> {
    let owner = record.owner as i64;
    let mut probed = None;
    if record.settlement == Settlement::AwaitingConfirmation {
        let (mut config, revision) = load_config(routes, owner).await?;
        if revision != record.base_revision {
            record.settlement = Settlement::RevisionChanged { revision };
            persist(routes, &mut record, version).await?;
            return Ok(record);
        }
        let cutover = plan(routes, &record, &config).await?;
        cutover.apply(&mut config).map_err(Failure::Refused)?;
        build_inventory(routes, owner, &config)
            .await?
            .map_err(Failure::Refused)?;
        probe(routes, record.owner, &cutover.after).await?;
        probed = Some(cutover.after.clone());
        record.settlement = Settlement::ServiceEndpoint {
            change: ServiceEndpointChange::Switching {
                approver: approver.into(),
                cutover,
                config,
            },
        };
        version = persist(routes, &mut record, version).await?;
    }

    if let Settlement::ServiceEndpoint {
        change:
            ServiceEndpointChange::Switching {
                approver,
                cutover,
                config,
            },
    } = record.settlement.clone()
    {
        if probed.as_ref() != Some(&cutover.after) {
            let (_, revision) = load_config(routes, owner).await?;
            // At a newer revision the same command can only recover its
            // existing receipt or report a version conflict.
            if revision == record.base_revision {
                probe(routes, record.owner, &cutover.after).await?;
            }
        }
        let command_id = format!("resource-change-apply:{}:{}", record.owner, record.id);
        let change =
            match write_config_command(routes, owner, &config, record.base_revision, command_id)
                .await
            {
                Ok(revision) => ServiceEndpointChange::Applied {
                    approver,
                    cutover,
                    revision,
                },
                Err(error) if error.code == "database_conflict" => {
                    ServiceEndpointChange::Conflict { approver, cutover }
                }
                Err(error) => return Err(error.into()),
            };
        record.settlement = Settlement::ServiceEndpoint { change };
        persist(routes, &mut record, version).await?;
    }
    Ok(record)
}

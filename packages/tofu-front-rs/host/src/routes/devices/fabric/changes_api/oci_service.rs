//! Launch and register an approved OCI service with recoverable settlement.

use super::{
    build_inventory, load_config, read_change, response, write_change, write_config_command,
    NativeRoutes, ReviewRequest, RouteStorageError,
};
use crate::routes::{
    resource_oci_runtime::OciRuntimeFailure, v4_bad_request, v4_not_found, v4_problem_with_code,
    v4_storage_problem,
};
use crate::BoxBody;
use http::{Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_resource_fabric::{
    changes::{ChangeIntent, ChangeRecord, OciDeployment, Settlement},
    oci_service::{OciService, OciServiceSpec},
};

enum Failure {
    Refused(String),
    Storage(RouteStorageError),
    Missing,
    RuntimeUnavailable(&'static str),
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
        Err(Failure::RuntimeUnavailable(message)) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "oci_runtime_unavailable",
            message,
            path,
            request_id,
        ),
    }
}

async fn persist(
    routes: &NativeRoutes,
    record: &mut ChangeRecord,
    revision: i64,
) -> Result<i64, Failure> {
    match write_change(routes, record, revision).await {
        Ok(revision) => Ok(revision),
        Err(error) if error.code == "database_conflict" => {
            let (current, revision) = read_change(routes, record.owner, &record.id)
                .await?
                .ok_or(Failure::Missing)?;
            *record = current;
            Ok(revision)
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
    let ChangeIntent::DeployOciService { spec } = &record.intent else {
        return Err(Failure::Missing);
    };
    let spec = spec.normalize().map_err(Failure::Refused)?;
    let owner = record.owner as i64;
    if record.settlement == Settlement::AwaitingConfirmation {
        let (_, revision) = load_config(routes, owner).await?;
        record.settlement = if revision == record.base_revision {
            Settlement::OciService {
                deployment: OciDeployment::Launching {
                    approver: approver.into(),
                    service: None,
                },
            }
        } else {
            Settlement::RevisionChanged { revision }
        };
        version = persist(routes, &mut record, version).await?;
    }

    let mut verified_here = false;
    if let Settlement::OciService {
        deployment:
            OciDeployment::Launching {
                approver,
                service: known,
            },
    } = record.settlement.clone()
    {
        let runtime = routes
            .resource_oci_runtime
            .as_ref()
            .ok_or(Failure::RuntimeUnavailable(
                "An accessible local OCI runtime is required on Home.",
            ))?;
        let readiness =
            routes
                .resource_endpoint_probe
                .as_ref()
                .ok_or(Failure::RuntimeUnavailable(
                    "Home's outbound route authority could not check the service.",
                ))?;
        let launch = runtime.ensure(record.owner, &record.id, &spec).await;
        let service = match launch {
            Ok(service)
                if known
                    .as_ref()
                    .is_none_or(|known| known.container_id == service.container_id) =>
            {
                service
            }
            Ok(_) | Err(OciRuntimeFailure::ContainerConflict) => {
                return fail(
                    routes,
                    record,
                    version,
                    approver,
                    known,
                    "The approved container identity changed.",
                )
                .await;
            }
            Err(OciRuntimeFailure::ImageDeclaresVolumes) => {
                return fail(
                    routes,
                    record,
                    version,
                    approver,
                    known,
                    "The image declares persistent volumes.",
                )
                .await;
            }
            Err(OciRuntimeFailure::ContainerExited) => {
                return fail(
                    routes,
                    record,
                    version,
                    approver,
                    known,
                    "The container exited before the service was registered.",
                )
                .await;
            }
            Err(OciRuntimeFailure::Unavailable) => {
                return Err(Failure::RuntimeUnavailable(
                    "The Home process cannot reach the local Docker daemon.",
                ))
            }
            Err(OciRuntimeFailure::UnsupportedEngine) => {
                return Err(Failure::RuntimeUnavailable(
                    "Loopback-only publishing requires Docker Engine 28 or later.",
                ))
            }
            Err(OciRuntimeFailure::ImageUnavailable) => {
                return Err(Failure::RuntimeUnavailable(
                    "The local Docker daemon could not obtain the reviewed image.",
                ))
            }
        };
        let url = service.readiness(&spec);
        if !readiness
            .status(record.owner, &url)
            .await
            .is_ok_and(|status| status.is_success())
        {
            if known.as_ref() != Some(&service) {
                record.settlement = Settlement::OciService {
                    deployment: OciDeployment::Launching {
                        approver,
                        service: Some(service),
                    },
                };
                persist(routes, &mut record, version).await?;
            }
            return Ok(record);
        }

        let (config, revision) = load_config(routes, owner).await?;
        if revision != record.base_revision {
            return fail(routes, record, version, approver, Some(service),
                "The resource configuration changed while the container started. The running endpoint is available for a new review.",
            ).await;
        }
        let (config, resource_id) = match ready_service(config, &spec, &service) {
            Ok(registration) => registration,
            Err(message) => {
                return fail(routes, record, version, approver, Some(service), &message).await
            }
        };
        build_inventory(routes, owner, &config)
            .await?
            .map_err(Failure::Refused)?;
        verified_here = true;
        record.settlement = Settlement::OciService {
            deployment: OciDeployment::Registering {
                approver,
                service,
                config,
                resource_id,
            },
        };
        version = persist(routes, &mut record, version).await?;
    }

    if let Settlement::OciService {
        deployment:
            OciDeployment::Registering {
                approver,
                service,
                config,
                resource_id,
            },
    } = record.settlement.clone()
    {
        if !verified_here {
            let (_, revision) = load_config(routes, owner).await?;
            if revision == record.base_revision {
                let runtime =
                    routes
                        .resource_oci_runtime
                        .as_ref()
                        .ok_or(Failure::RuntimeUnavailable(
                            "An accessible local OCI runtime is required on Home.",
                        ))?;
                let current = runtime.ensure(record.owner, &record.id, &spec).await;
                match current {
                    Ok(current) if current == service => {}
                    Ok(_)
                    | Err(
                        OciRuntimeFailure::ContainerConflict | OciRuntimeFailure::ContainerExited,
                    ) => {
                        return fail(
                            routes,
                            record,
                            version,
                            approver,
                            Some(service),
                            "The container or its published address changed before registration.",
                        )
                        .await;
                    }
                    Err(_) => {
                        return Err(Failure::RuntimeUnavailable(
                            "Home could not verify the approved container.",
                        ))
                    }
                }
                let readiness =
                    routes
                        .resource_endpoint_probe
                        .as_ref()
                        .ok_or(Failure::RuntimeUnavailable(
                            "Home's outbound route authority could not check the service.",
                        ))?;
                if !readiness
                    .status(record.owner, &service.readiness(&spec))
                    .await
                    .is_ok_and(|status| status.is_success())
                {
                    return Ok(record);
                }
            }
        }
        let command = format!("resource-change-apply:{}:{}", record.owner, record.id);
        record.settlement = Settlement::OciService {
            deployment: match write_config_command(routes, owner, &config, record.base_revision, command).await {
                Ok(revision) => OciDeployment::Ready { approver, service, resource_id, revision },
                Err(error) if error.code == "database_conflict" => OciDeployment::Failed {
                    approver, service: Some(service),
                    reason: "The resource configuration changed before registration. The running endpoint is available for a new review.".into(),
                },
                Err(error) => return Err(error.into()),
            },
        };
        persist(routes, &mut record, version).await?;
    }
    Ok(record)
}

async fn fail(
    routes: &NativeRoutes,
    mut record: ChangeRecord,
    version: i64,
    approver: String,
    service: Option<OciService>,
    reason: &str,
) -> Result<ChangeRecord, Failure> {
    record.settlement = Settlement::OciService {
        deployment: OciDeployment::Failed {
            approver,
            service,
            reason: reason.into(),
        },
    };
    persist(routes, &mut record, version).await?;
    Ok(record)
}

fn ready_service(
    config: Map<String, Value>,
    spec: &OciServiceSpec,
    service: &OciService,
) -> Result<(Map<String, Value>, String), String> {
    let intent = ChangeIntent::RegisterService {
        name: spec.name.clone(),
        endpoint: service.endpoint(),
    };
    let resource_id = intent.preview()?["resource_id"]
        .as_str()
        .expect("service ID")
        .to_owned();
    let mut config = intent.next_config(config, "")?;
    let node = config["service_nodes"]
        .as_array_mut()
        .and_then(|nodes| nodes.iter_mut().find(|node| node["node_id"] == resource_id))
        .ok_or("The new container service registration is missing.")?;
    node["health"] = json!("healthy");
    node["services"][0]["health"] = json!("healthy");
    Ok((config, resource_id))
}

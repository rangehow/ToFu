//! Move one deployed model through the owner's existing routing and grants.

use super::{
    integrity_err, read_change, response, write_change, NativeRoutes, ReviewRequest,
    RouteStorageError,
};
use crate::routes::{
    http_client::resolve_secret_plaintext, now_millis, resource_endpoint_probe::ModelCatalogProbe,
    v4_bad_request, v4_not_found, v4_problem_with_code, v4_storage_problem,
};
use crate::BoxBody;
use http::{Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tofu_model_routing::{
    domain::{NativeModelSelection, ProviderOfferingRef},
    model_defaults::ModelDefaultsTable,
    selection::CompiledAuthority,
    traversal::{compile_candidates, CompileOptions, CompiledCandidate},
};
use tofu_resource_fabric::{
    changes::{ChangeIntent, ChangeRecord, ModelEndpointChange, Settlement},
    model_cutover::ModelCutover,
};

enum Failure {
    Refused(String),
    Storage(RouteStorageError),
    Missing,
    ReviewRequired,
    Unavailable,
    ModelMissing,
}

impl From<RouteStorageError> for Failure {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

fn respond(
    request: &ReviewRequest<'_>,
    result: Result<ChangeRecord, Failure>,
) -> Response<BoxBody> {
    let ReviewRequest {
        method,
        path,
        request_id,
    } = *request;
    match result {
        Ok(record) => response(method, path, request_id, &record, true, StatusCode::OK),
        Err(Failure::Refused(message)) => v4_bad_request(method, &message, path, request_id),
        Err(Failure::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(Failure::Missing) => {
            v4_not_found(method, "Resource change not found.", path, request_id)
        }
        Err(Failure::ReviewRequired) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "model_endpoint_review_required",
            "Review the current model connection and destination before confirming.",
            path,
            request_id,
        ),
        Err(Failure::Unavailable) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "model_catalog_unavailable",
            "The target connection did not return its model catalog.",
            path,
            request_id,
        ),
        Err(Failure::ModelMissing) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "model_catalog_missing_wire",
            "The target connection's catalog did not list the exact model request name.",
            path,
            request_id,
        ),
    }
}

pub(super) fn in_tenant(record: &ChangeRecord, tenant: &str) -> bool {
    match &record.settlement {
        Settlement::ModelEndpoint { change } => change.tenant() == tenant,
        _ => true,
    }
}

async fn authority(
    routes: &NativeRoutes,
    owner: u64,
    tenant: &str,
) -> Result<(i64, Value), Failure> {
    let payload = Map::from_iter([
        ("owner_user_id".to_owned(), json!(owner)),
        ("tenant_id".to_owned(), json!(tenant)),
    ]);
    let row = routes.query("model_routing.get", payload).await?;
    let revision = row["revision"]
        .as_i64()
        .filter(|revision| *revision >= 0)
        .ok_or_else(|| {
            Failure::Refused("Register the model connection before moving its deployment.".into())
        })?;
    let document = row["document"].clone();
    if document["revision"] != revision {
        return Err(integrity_err("Model routing authority revision is invalid.").into());
    }
    Ok((revision, document))
}

pub(super) async fn prepare(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    tenant: &str,
    record: ChangeRecord,
    version: i64,
) -> Response<BoxBody> {
    respond(request, review(routes, tenant, record, version).await)
}

async fn review(
    routes: &NativeRoutes,
    tenant: &str,
    mut record: ChangeRecord,
    version: i64,
) -> Result<ChangeRecord, Failure> {
    if !in_tenant(&record, tenant) {
        return Err(Failure::Missing);
    }
    if record.settlement != Settlement::AwaitingConfirmation {
        return Ok(record);
    }
    let (revision, mut document) = authority(routes, record.owner, tenant).await?;
    let cutover = match &record.intent {
        ChangeIntent::MoveModelEndpoint {
            deployment_id,
            target_connection_id,
            catalog_endpoint,
        } => ModelCutover::plan(
            &document,
            deployment_id,
            target_connection_id,
            catalog_endpoint.as_deref(),
        )
        .map_err(Failure::Refused)?,
        ChangeIntent::RollbackModelEndpoint { change_id } => {
            let (original, _) = read_change(routes, record.owner, change_id)
                .await?
                .ok_or(Failure::Missing)?;
            match (original.intent, original.settlement) {
                (
                    ChangeIntent::MoveModelEndpoint { .. },
                    Settlement::ModelEndpoint {
                        change:
                            ModelEndpointChange::Applied {
                                tenant: approved_tenant,
                                cutover,
                                ..
                            },
                    },
                ) if approved_tenant == tenant => cutover.reverse(),
                _ => return Err(Failure::Missing),
            }
        }
        _ => return Err(Failure::Missing),
    };
    cutover.apply(&mut document).map_err(Failure::Refused)?;
    let mut health = routes
        .route_health_for_owner(i64::try_from(record.owner).unwrap_or(0), tenant)
        .await;
    catalog_candidates(&document, &cutover, &mut health)?;
    record.base_revision = revision;
    record.settlement = Settlement::ModelEndpoint {
        change: ModelEndpointChange::Reviewed {
            tenant: tenant.into(),
            cutover,
            routing_revision: revision,
        },
    };
    persist(routes, &mut record, tenant, version).await?;
    Ok(record)
}

pub(super) async fn confirm(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    tenant: &str,
    approver: &str,
    record: ChangeRecord,
    version: i64,
) -> Response<BoxBody> {
    respond(
        request,
        settle(routes, tenant, approver, record, version).await,
    )
}

async fn persist(
    routes: &NativeRoutes,
    record: &mut ChangeRecord,
    tenant: &str,
    version: i64,
) -> Result<i64, Failure> {
    match write_change(routes, record, version).await {
        Ok(next) => Ok(next),
        Err(error) if error.code == "database_conflict" => {
            let (current, next) = read_change(routes, record.owner, &record.id)
                .await?
                .ok_or(Failure::Missing)?;
            if !in_tenant(&current, tenant) {
                return Err(Failure::Missing);
            }
            *record = current;
            Ok(next)
        }
        Err(error) => Err(error.into()),
    }
}

async fn settle(
    routes: &NativeRoutes,
    tenant: &str,
    approver: &str,
    mut record: ChangeRecord,
    mut version: i64,
) -> Result<ChangeRecord, Failure> {
    if !in_tenant(&record, tenant) {
        return Err(Failure::Missing);
    }
    if record.settlement == Settlement::AwaitingConfirmation {
        return Err(Failure::ReviewRequired);
    }
    let mut verified = None;
    if let Settlement::ModelEndpoint {
        change:
            ModelEndpointChange::Reviewed {
                cutover,
                routing_revision,
                ..
            },
    } = record.settlement.clone()
    {
        let (revision, mut document) = authority(routes, record.owner, tenant).await?;
        if revision != routing_revision {
            record.settlement = Settlement::ModelEndpoint {
                change: ModelEndpointChange::Conflict {
                    tenant: tenant.into(),
                    approver: approver.into(),
                    cutover,
                },
            };
            persist(routes, &mut record, tenant, version).await?;
            return Ok(record);
        }
        cutover.apply(&mut document).map_err(Failure::Refused)?;
        verify_catalog(routes, record.owner, tenant, &document, &cutover).await?;
        verified = Some(cutover.clone());
        document["revision"] = revision
            .checked_add(1)
            .ok_or_else(|| integrity_err("Model routing revision exhausted."))?
            .into();
        record.settlement = Settlement::ModelEndpoint {
            change: ModelEndpointChange::Switching {
                tenant: tenant.into(),
                approver: approver.into(),
                cutover,
                routing_revision,
                document,
                updated_at: now(),
            },
        };
        version = persist(routes, &mut record, tenant, version).await?;
    }
    if let Settlement::ModelEndpoint {
        change:
            ModelEndpointChange::Switching {
                approver,
                cutover,
                routing_revision,
                document,
                updated_at,
                ..
            },
    } = record.settlement.clone()
    {
        if verified.as_ref() != Some(&cutover) {
            let (revision, _) = authority(routes, record.owner, tenant).await?;
            if revision == routing_revision {
                verify_catalog(routes, record.owner, tenant, &document, &cutover).await?;
            }
        }
        let command = format!("resource-model-cutover:{}:{}", record.owner, record.id);
        let args = Map::from_iter([
            ("owner_user_id".to_owned(), json!(record.owner)),
            ("tenant_id".to_owned(), json!(tenant)),
            ("expected_revision".to_owned(), json!(routing_revision)),
            ("document".to_owned(), document),
            ("updated_at".to_owned(), json!(updated_at)),
        ]);
        let result = routes
            .command("model_routing.commit", args, Some(command))
            .await;
        let change = match result {
            Ok(reply) => ModelEndpointChange::Applied {
                tenant: tenant.into(),
                approver,
                cutover,
                revision: reply["revision"].as_i64().ok_or_else(|| {
                    integrity_err("Model endpoint cutover has no committed revision.")
                })?,
            },
            Err(error) if error.code == "database_conflict" => ModelEndpointChange::Conflict {
                tenant: tenant.into(),
                approver,
                cutover,
            },
            Err(error) => return Err(error.into()),
        };
        record.settlement = Settlement::ModelEndpoint { change };
        persist(routes, &mut record, tenant, version).await?;
    }
    Ok(record)
}

fn now() -> f64 {
    now_millis() as f64 / 1000.0
}

fn catalog_candidates(
    document: &Value,
    cutover: &ModelCutover,
    health: &mut tofu_model_routing::health::HealthTable,
) -> Result<Vec<CompiledCandidate>, Failure> {
    let existing_formats = document["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|connection| connection["thinking_format"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    // This moves an existing deployment only. Normalization validates the
    // candidate and the same routing compiler proves an existing grant.
    let authority = CompiledAuthority::build(
        document,
        false,
        &ModelDefaultsTable::default(),
        &existing_formats,
    )
    .map_err(|error| Failure::Refused(error.message))?;
    let provider_id = authority
        .accesses
        .get(&cutover.provider_access)
        .and_then(|access| access["provider_id"].as_str())
        .ok_or_else(|| {
            Failure::Refused("The deployment's provider access is unavailable.".into())
        })?;
    let selection = NativeModelSelection {
        model: None,
        provider_offering: Some(ProviderOfferingRef {
            provider_id: provider_id.into(),
            offering_id: cutover.offering.clone(),
        }),
        preferred_provider_id: String::new(),
    };
    let now_s = now();
    let options = CompileOptions {
        excluded_deployment_ids: document["deployments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|route| route["deployment_id"].as_str())
            .filter(|id| *id != cutover.deployment)
            .map(str::to_owned)
            .collect(),
        now: now_s,
        health_now: Some(now_s),
        ..CompileOptions::default()
    };
    let candidates: Vec<_> = compile_candidates(&authority, &selection, &options, Some(health))
        .map_err(|error| Failure::Refused(error.message))?
        .candidates
        .into_iter()
        .filter(|candidate| {
            candidate.connection["connection_id"] == cutover.after.id
                && matches!(
                    candidate.credential["kind"].as_str(),
                    Some("local_identity" | "api_key")
                )
        })
        .collect();
    if candidates.is_empty() {
        return Err(Failure::Refused(
            "The target requires an existing model grant on an API key or local identity.".into(),
        ));
    }
    Ok(candidates)
}

async fn verify_catalog(
    routes: &NativeRoutes,
    owner: u64,
    tenant: &str,
    document: &Value,
    cutover: &ModelCutover,
) -> Result<(), Failure> {
    let transport = routes
        .resource_endpoint_probe
        .as_ref()
        .ok_or(Failure::Unavailable)?;
    let mut health = routes
        .route_health_for_owner(i64::try_from(owner).unwrap_or(0), tenant)
        .await;
    let candidates = catalog_candidates(document, cutover, &mut health)?;
    for candidate in candidates {
        let credential = &candidate.credential;
        let secret = credential["secret_reference"].as_str().unwrap_or_default();
        let (key, secret_headers) = if secret.is_empty() && credential["kind"] == "local_identity" {
            (None, None)
        } else {
            let Some(plaintext) = resolve_secret_plaintext(
                routes.route_store(),
                &routes.config_dir(),
                owner as i64,
                tenant,
                secret,
            )
            .await
            else {
                continue;
            };
            let Some(auth) = decode_probe_secret(plaintext) else {
                continue;
            };
            auth
        };
        let mut headers = BTreeMap::new();
        for source in [
            candidate.connection["extra_headers"].as_object(),
            candidate.deployment["extra_headers"].as_object(),
            secret_headers.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            for (key, value) in source {
                let name = key.to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "authorization" | "proxy-authorization" | "host"
                ) {
                    continue;
                }
                if let Some(value) = value.as_str() {
                    headers.insert(name, value.to_owned());
                }
            }
        }
        let headers = headers.into_iter().collect::<Vec<_>>();
        return transport
            .has_model(ModelCatalogProbe {
                owner,
                url: &cutover.after.target.readiness,
                wire_models: &[cutover.wire_model.as_str()],
                bearer: key.as_deref(),
                headers: &headers,
            })
            .await
            .map_err(|_| Failure::Unavailable)?
            .then_some(())
            .ok_or(Failure::ModelMissing);
    }
    Err(Failure::Refused(
        "The existing credential for the target connection could not be opened.".into(),
    ))
}

fn decode_probe_secret(plaintext: String) -> Option<(Option<String>, Option<Map<String, Value>>)> {
    if let Ok(Value::Object(mut envelope)) = serde_json::from_str::<Value>(&plaintext) {
        if envelope["format"] != "tofu.credential-secret/v1"
            || envelope["oauth"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        {
            return None;
        }
        let key = envelope
            .remove("api_key")
            .and_then(|value| value.as_str().map(str::to_owned))
            .filter(|key| !key.is_empty());
        let headers = envelope
            .remove("extra_headers")
            .and_then(|value| value.as_object().cloned());
        return (key.is_some() || headers.as_ref().is_some_and(|headers| !headers.is_empty()))
            .then_some((key, headers));
    }
    (!plaintext.is_empty()).then_some((Some(plaintext), None))
}

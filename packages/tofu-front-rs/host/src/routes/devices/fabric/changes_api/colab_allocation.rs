//! Resolve Colab requirements and settle approved creation through Google's REST authority.

use super::{read_change, response, write_change, NativeRoutes, ReviewRequest};
use crate::routes::{
    colab::{access, Access, AccessError},
    random_hex, v4_not_found,
};
use crate::BoxBody;
use http::{Response, StatusCode};
use tofu_resource_fabric::{
    changes::{ChangeIntent, ChangeRecord, ColabAllocation, ColabOutcome, Settlement},
    colab::{self, Operation, Runtime},
};

impl ReviewRequest<'_> {
    fn result(&self, record: &ChangeRecord) -> Response<BoxBody> {
        response(
            self.method,
            self.path,
            self.request_id,
            record,
            true,
            StatusCode::OK,
        )
    }

    fn error(&self, error: AccessError) -> Response<BoxBody> {
        error.response(self.method, self.path, self.request_id)
    }

    fn missing(&self) -> Response<BoxBody> {
        v4_not_found(
            self.method,
            "Resource change not found.",
            self.path,
            self.request_id,
        )
    }

    async fn persist(
        &self,
        routes: &NativeRoutes,
        record: &mut ChangeRecord,
        revision: i64,
    ) -> Result<i64, Response<BoxBody>> {
        match write_change(routes, record, revision).await {
            Ok(next) => Ok(next),
            Err(error) if error.code == "database_conflict" => {
                match read_change(routes, record.owner, &record.id).await {
                    Ok(Some((current, _))) => Err(self.result(&current)),
                    Ok(None) => Err(self.missing()),
                    Err(error) => Err(self.error(AccessError::Storage(error))),
                }
            }
            Err(error) => Err(self.error(AccessError::Storage(error))),
        }
    }
}

fn provider_problem(status: StatusCode, code: &'static str, message: &'static str) -> AccessError {
    AccessError::Provider(status, code, message)
}

pub(super) async fn prepare(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    owner: i64,
    mut record: ChangeRecord,
    revision: i64,
) -> Response<BoxBody> {
    let ChangeIntent::PrepareColab { requirements } = &record.intent else {
        return request.missing();
    };
    if record.settlement != Settlement::AwaitingConfirmation {
        return request.result(&record);
    }
    let connection = match access(routes, owner, None).await {
        Ok(connection) => connection,
        Err(error) => return request.error(error),
    };
    let runtimes = match connection.runtimes().await {
        Ok(runtimes) => runtimes,
        Err(error) => return request.error(error),
    };
    let allocation = if let Some(runtime) = requirements.reusable(&runtimes) {
        ColabAllocation::Ready {
            grant_id: connection.grant_id,
            runtime: runtime.clone(),
            outcome: ColabOutcome::Reused,
            approver: None,
        }
    } else {
        let specs = match connection.specs().await {
            Ok(specs) => specs,
            Err(error) => return request.error(error),
        };
        let Some(spec) = requirements.eligible(&specs) else {
            return request.error(provider_problem(
                StatusCode::CONFLICT, "colab_no_eligible_spec", "This Google account has no matching Colab runtime or eligible hardware specification.",
            ));
        };
        ColabAllocation::Offered {
            grant_id: connection.grant_id,
            spec: spec.clone(),
        }
    };
    record.settlement = Settlement::Colab { allocation };
    match request.persist(routes, &mut record, revision).await {
        Ok(_) => request.result(&record),
        Err(response) => response,
    }
}

pub(super) async fn confirm(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    approver: &str,
    mut record: ChangeRecord,
    mut revision: i64,
) -> Response<BoxBody> {
    if record.settlement == Settlement::AwaitingConfirmation {
        return request.error(provider_problem(
            StatusCode::CONFLICT, "colab_review_required", "Check for a reusable Colab runtime and review the proposed hardware before confirming.",
        ));
    }
    if let Settlement::Colab {
        allocation: ColabAllocation::Offered { grant_id, spec },
    } = &record.settlement
    {
        let connection = match access(routes, record.owner as i64, Some(grant_id)).await {
            Ok(connection) => connection,
            Err(error) => return request.error(error),
        };
        let runtimes = match connection.runtimes().await {
            Ok(runtimes) => runtimes,
            Err(error) => return request.error(error),
        };
        let allocation = match runtimes
            .into_iter()
            .find(|runtime| &runtime.runtime_spec == spec)
        {
            Some(runtime) => ColabAllocation::Ready {
                grant_id: grant_id.clone(),
                runtime,
                outcome: ColabOutcome::Reused,
                approver: Some(approver.to_owned()),
            },
            None => {
                let request_id = match provider_request_id() {
                    Ok(id) => id,
                    Err(()) => {
                        return request.error(provider_problem(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "colab_approval_unavailable",
                            "A stable Colab request identifier could not be allocated.",
                        ))
                    }
                };
                ColabAllocation::Creating {
                    grant_id: grant_id.clone(),
                    spec: spec.clone(),
                    approver: approver.to_owned(),
                    request_id,
                    runtime_id: colab::allocation_runtime_id(grant_id, spec),
                    operation: None,
                }
            }
        };
        // Claim the exact spec, account, and provider request before any
        // operation that could consume Google quota. A competing confirmation
        // reads the winning receipt and cannot widen this approval.
        record.settlement = Settlement::Colab { allocation };
        revision = match request.persist(routes, &mut record, revision).await {
            Ok(revision) => revision,
            Err(response) => return response,
        };
    }
    let Settlement::Colab {
        allocation:
            current @ (ColabAllocation::Creating { grant_id, .. }
            | ColabAllocation::Waiting { grant_id, .. }),
    } = &record.settlement
    else {
        return request.result(&record);
    };
    let connection = match access(routes, record.owner as i64, Some(grant_id)).await {
        Ok(connection) => connection,
        Err(error) => return request.error(error),
    };
    let next = match reconcile(&connection, current).await {
        Ok(Some(next)) => next,
        Ok(None) => return request.result(&record),
        Err(error) => return request.error(error),
    };
    record.settlement = Settlement::Colab { allocation: next };
    match request.persist(routes, &mut record, revision).await {
        Ok(_) => request.result(&record),
        Err(response) => response,
    }
}

fn provider_request_id() -> Result<String, ()> {
    let mut bytes = random_hex(16).map_err(|_| ())?.into_bytes();
    // RFC 9562 version and variant bits. The remaining bits stay random.
    bytes[12] = b'4';
    bytes[16] = match bytes[16] {
        b'0' | b'4' | b'8' | b'c' => b'8',
        b'1' | b'5' | b'9' | b'd' => b'9',
        b'2' | b'6' | b'a' | b'e' => b'a',
        _ => b'b',
    };
    let hex = String::from_utf8(bytes).map_err(|_| ())?;
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

async fn reconcile(
    connection: &Access<'_>,
    current: &ColabAllocation,
) -> Result<Option<ColabAllocation>, AccessError> {
    let (grant_id, spec, approver, request_id, runtime_id, operation) = match current {
        ColabAllocation::Creating {
            grant_id,
            spec,
            approver,
            request_id,
            runtime_id,
            operation,
        } => (grant_id, spec, approver, request_id, runtime_id, operation),
        ColabAllocation::Waiting {
            grant_id,
            spec,
            approver,
            request_id,
            runtime_id,
            operation,
        } => (grant_id, spec, approver, request_id, runtime_id, operation),
        _ => unreachable!("only an approved allocation can reach the Colab effect"),
    };
    let name = format!("runtimes/{runtime_id}");
    let unknown = || {
        provider_problem(StatusCode::BAD_GATEWAY, "colab_creation_unconfirmed",
        "Google has not confirmed the Colab runtime. Check the approved request again to reconcile its result.")
    };
    let ready = |runtime: Runtime| {
        if runtime.name != name || runtime.runtime_spec != *spec {
            return Err(unknown());
        }
        Ok(Some(ColabAllocation::Ready {
            grant_id: grant_id.clone(),
            runtime,
            outcome: ColabOutcome::Created,
            approver: Some(approver.clone()),
        }))
    };

    // The runtime is an independent provider receipt, including when Google
    // committed its assignment but the creation response never reached Tofu.
    let runtime = connection
        .send(colab::get_runtime(&name).ok_or_else(unknown)?)
        .await?;
    if runtime.status.is_success() {
        return ready(colab::parse_runtime(runtime.body).map_err(|_| unknown())?);
    }
    if runtime.status != StatusCode::NOT_FOUND {
        return Err(unknown());
    }

    let provider_request = match operation {
        Some(operation) => colab::get_operation(operation).ok_or_else(unknown)?,
        None => colab::create_runtime(runtime_id, request_id, spec),
    };
    let reply = connection.send(provider_request).await?;
    if !reply.status.is_success() {
        return Err(unknown());
    }
    match colab::parse_operation(reply.body).map_err(|_| unknown())? {
        Operation::Succeeded(runtime) => ready(runtime),
        Operation::Failed(6) => Ok(None), // ALREADY_EXISTS, independently verify the deterministic runtime name.
        Operation::Failed(provider_code) if colab::capacity_wait(provider_code, None) => {
            // No slot right now: keep the approved request queued in the
            // background with a fresh request id instead of failing it.
            Ok(Some(ColabAllocation::Waiting {
                grant_id: grant_id.clone(),
                spec: spec.clone(),
                approver: approver.clone(),
                request_id: colab::next_request_id(request_id),
                runtime_id: runtime_id.clone(),
                operation: None,
            }))
        }
        Operation::Failed(provider_code) => Ok(Some(ColabAllocation::Failed {
            approver: approver.clone(),
            spec: spec.clone(),
            provider_code,
            reason: None,
        })),
        Operation::Pending(name) if operation.as_ref() == Some(&name) => Ok(None),
        Operation::Pending(_) if operation.is_some() => Err(unknown()),
        Operation::Pending(name) => Ok(Some(ColabAllocation::Creating {
            grant_id: grant_id.clone(),
            spec: spec.clone(),
            approver: approver.clone(),
            request_id: request_id.clone(),
            runtime_id: runtime_id.clone(),
            operation: Some(name),
        })),
    }
}

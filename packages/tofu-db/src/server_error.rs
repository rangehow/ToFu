//! Wire error response classification and structured daemon error logging.
//!
//! Expected speculative cache-only misses pass `log_error = false` so they
//! never flood `native-storage-host.log` with fake `code=database_conflict`
//! error entries before falling back to pinned reads.

use super::{
    AdmissionError, Request, Response, SemanticExecutionError, STATUS_BAD_REQUEST, STATUS_CONFLICT,
    STATUS_DEADLINE_ELAPSED, STATUS_FORBIDDEN, STATUS_INTEGRITY_FAILURE, STATUS_INTERNAL,
    STATUS_NOT_IMPLEMENTED, STATUS_RESOURCE_EXHAUSTED, STATUS_UNAVAILABLE,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SessionDispatchError {
    Admission(AdmissionError),
    Execution(SemanticExecutionError),
}

pub(super) fn error_response(
    request: &Request,
    response_schema_id: u32,
    error: SessionDispatchError,
) -> Response {
    error_response_with_logging(request, response_schema_id, error, true)
}

pub(super) fn error_response_with_logging(
    request: &Request,
    response_schema_id: u32,
    error: SessionDispatchError,
    log_error: bool,
) -> Response {
    let (status, code, retryable, error_message) = match &error {
        SessionDispatchError::Admission(admission) => {
            let status = match admission {
                AdmissionError::AuthorityScopeMismatch => STATUS_FORBIDDEN,
                AdmissionError::DeadlineElapsed => STATUS_DEADLINE_ELAPSED,
                _ => STATUS_BAD_REQUEST,
            };
            let code = admission.code();
            (status, code, admission.retryable(), code.to_owned())
        }
        SessionDispatchError::Execution(execution) => {
            let status = match execution {
                SemanticExecutionError::InvalidPayload
                | SemanticExecutionError::InvalidPayloadFence(_)
                | SemanticExecutionError::ToolResultQuery(_, _)
                | SemanticExecutionError::DiagnosticInvalidPayload
                | SemanticExecutionError::SearchCursorInvalidPayload => STATUS_BAD_REQUEST,
                SemanticExecutionError::DiagnosticUnsupported => STATUS_NOT_IMPLEMENTED,
                SemanticExecutionError::NotFound => STATUS_BAD_REQUEST,
                SemanticExecutionError::AuthorityScopeMismatch => STATUS_FORBIDDEN,
                SemanticExecutionError::DeadlineElapsed => STATUS_DEADLINE_ELAPSED,
                SemanticExecutionError::UnsupportedOperation => STATUS_NOT_IMPLEMENTED,
                SemanticExecutionError::Conflict | SemanticExecutionError::ConflictFence(_) => {
                    STATUS_CONFLICT
                }
                // Legacy serves this code as a bare 500 fallthrough; tofu-db
                // classifies it as the caller-correctable conflict it is.
                SemanticExecutionError::PluginStorageIncompatible => STATUS_CONFLICT,
                SemanticExecutionError::TurnInProgress
                | SemanticExecutionError::TurnLaneAdvanced
                | SemanticExecutionError::TurnParentInvalid
                | SemanticExecutionError::TurnProjectionStale
                | SemanticExecutionError::TurnSupersededByHuman
                | SemanticExecutionError::TurnLaterTurnsUnacknowledged
                | SemanticExecutionError::TurnLaterTurnsChanged => STATUS_CONFLICT,
                SemanticExecutionError::Integrity(_) => STATUS_INTEGRITY_FAILURE,
                SemanticExecutionError::Internal(_) => STATUS_INTERNAL,
                SemanticExecutionError::StorageUnavailable
                | SemanticExecutionError::StorageFull
                | SemanticExecutionError::CacheOnlyMiss => STATUS_UNAVAILABLE,
                SemanticExecutionError::PayloadTooLarge
                | SemanticExecutionError::ResourceExhausted(_)
                | SemanticExecutionError::ResourceBound(_)
                | SemanticExecutionError::CapacityBusy => STATUS_RESOURCE_EXHAUSTED,
            };
            let code = execution.code();
            // Integrity and internal failures, literal validation and
            // conflict fences, deterministic resource bounds and counted
            // transient refusals carry their exact fixed diagnostic, and a
            // full volume its fixed cause; every other code keeps echoing the
            // code as the message.
            let error_message = match &execution {
                SemanticExecutionError::Integrity(message)
                | SemanticExecutionError::Internal(message) => message.clone(),
                SemanticExecutionError::InvalidPayloadFence(reason) => reason.clone(),
                SemanticExecutionError::ConflictFence(reason) => (*reason).to_owned(),
                SemanticExecutionError::SearchCursorInvalidPayload => {
                    "invalid conversation search cursor".to_owned()
                }
                // Defense in depth: execution boundaries wrap payload
                // refusals with their operation context, but a refusal
                // reaching this layer unwrapped still names its operation
                // here instead of echoing the bare code as the message.
                SemanticExecutionError::InvalidPayload => {
                    format!("{}: invalid payload", request.operation)
                }
                SemanticExecutionError::DiagnosticInvalidPayload => {
                    format!("{}: invalid diagnostic payload", request.operation)
                }
                SemanticExecutionError::StorageFull => "storage_full".to_owned(),
                SemanticExecutionError::ResourceBound(bound) => bound.message().to_owned(),
                SemanticExecutionError::ResourceExhausted(refusal) => refusal.message().to_owned(),
                _ => code.to_owned(),
            };
            (status, code, execution.retryable(), error_message)
        }
    };
    // Every refused request leaves a server-side trace naming the operation,
    // the wire code, the fence/diagnostic message and the correlation id, so
    // a client-side `database_protocol_error` can be matched to the exact
    // request and validation fence in the daemon log. Expected speculative
    // cache-only fallback misses suppress this log (`log_error = false`).
    if log_error {
        let correlation_id = hex::encode(request.correlation_id);
        let resource_reason = match &error {
            SessionDispatchError::Execution(SemanticExecutionError::ResourceExhausted(refusal)) => {
                format!(" resource_exhaustion_reason={}", refusal.reason())
            }
            _ => String::new(),
        };
        let log_line = format!(
            "operation={} code={} retryable={} correlation_id={} message={}{}",
            request.operation, code, retryable, correlation_id, error_message, resource_reason
        );
        let expected_optimistic_cas = matches!(
            &error,
            SessionDispatchError::Execution(SemanticExecutionError::ConflictFence(
                "StaleCasRejected" | crate::semantic_executor::VERSION_CONFLICT
            ))
        );
        if expected_optimistic_cas {
            crate::engine_log::info("request_cas_conflict", &log_line);
        } else {
            crate::engine_log::error("request_error", &log_line);
        }
    }
    Response {
        correlation_id: request.correlation_id,
        schema_id: response_schema_id,
        payload: Vec::new(),
        status,
        error_code: Some(code.to_owned()),
        error_message: Some(error_message),
        retryable,
    }
}

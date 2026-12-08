use super::{
    canonical_json, map_storage_error, optional_nonnegative_integer, payload_object,
    positive_identity, SemanticExecutionError,
};
use crate::authority::AuthorityDatabase;
use crate::semantic::AdmittedRequest;
use crate::turn_search_projection::ConversationSearchRequest;
use crate::turn_search_projection::TurnSearchProjection;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use std::time::Duration;
use std::time::Instant;

struct ParsedSearchParams {
    tenant_id: u64,
    user_id: u64,
    limit: usize,
    snippet_radius: usize,
    deadline_budget: Duration,
    page_mode: bool,
}

fn parse_search_admitted_params(
    admitted: &AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<(ParsedSearchParams, Map<String, Value>), SemanticExecutionError> {
    if now_unix_ms >= admitted.request.deadline_unix_ms {
        return Err(SemanticExecutionError::DeadlineElapsed);
    }
    if admitted.operation.name != "conversation.search" {
        return Err(SemanticExecutionError::UnsupportedOperation);
    }
    let payload = payload_object(&admitted.request.payload)?;
    let user_id = positive_identity(&payload, "user_id")?;
    if user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    if payload.get("query").and_then(Value::as_str).is_none() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let limit = optional_nonnegative_integer(&payload, "limit", 50)?;
    let snippet_radius = optional_nonnegative_integer(&payload, "snippet_radius", 40)?;
    let limit = usize::try_from(limit).map_err(|_| SemanticExecutionError::InvalidPayload)?;
    let snippet_radius =
        usize::try_from(snippet_radius).map_err(|_| SemanticExecutionError::InvalidPayload)?;
    let deadline_budget = Duration::from_millis(
        admitted
            .request
            .deadline_unix_ms
            .saturating_sub(now_unix_ms),
    );
    let page_mode = match payload.get("page") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    if let Some(cursor_val) = payload.get("cursor") {
        if !cursor_val.is_null() && !cursor_val.is_string() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
    }
    Ok((
        ParsedSearchParams {
            tenant_id,
            user_id,
            limit,
            snippet_radius,
            deadline_budget,
            page_mode,
        },
        payload,
    ))
}

fn encode_search_page_result(
    result: crate::turn_search_projection::ConversationSearchPageWithCoverage,
    pending_invalidations: bool,
    page_mode: bool,
) -> Result<Vec<u8>, SemanticExecutionError> {
    let encoded = if page_mode {
        let incomplete = result.page.incomplete;
        let mut value = serde_json::to_value(result.page)
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        let mut reasons = Vec::new();
        if result.source_incomplete {
            reasons.push("oversize_source");
        }
        if incomplete {
            reasons.push("scan_continuation");
        }
        value["coverage"] = json!(if !reasons.is_empty() {
            "partial"
        } else if result.owner_indexing_durable || pending_invalidations {
            "indexing"
        } else {
            "ready"
        });
        value["coverage_reasons"] = json!(reasons);
        Ok(value)
    } else {
        serde_json::to_value(result.page.items)
    }
    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
    canonical_json(&encoded)
}

pub(crate) fn execute_search_admitted_on_database(
    database: &AuthorityDatabase,
    owner_admitted: bool,
    pending_invalidations: bool,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<Vec<u8>, SemanticExecutionError> {
    let (params, payload) = parse_search_admitted_params(&admitted, now_unix_ms)?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let cursor = match payload.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let started_at = Instant::now();
    let result = crate::turn_search_projection::search_page_with_coverage_in_database(
        database,
        owner_admitted,
        &ConversationSearchRequest {
            tenant_id: params.tenant_id,
            owner_user_id: params.user_id,
            query: query.to_owned(),
            limit: params.limit,
            snippet_radius: params.snippet_radius,
        },
        cursor,
        params.page_mode,
        || started_at.elapsed() >= params.deadline_budget,
    )
    .map_err(map_storage_error)?;
    encode_search_page_result(result, pending_invalidations, params.page_mode)
}

pub fn execute_search_admitted_request(
    projection: &TurnSearchProjection,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<Vec<u8>, SemanticExecutionError> {
    let (params, payload) = parse_search_admitted_params(&admitted, now_unix_ms)?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let cursor = match payload.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let started_at = Instant::now();
    let (result, pending_invalidations) = projection
        .search_page_with_coverage_until(
            &ConversationSearchRequest {
                tenant_id: params.tenant_id,
                owner_user_id: params.user_id,
                query: query.to_owned(),
                limit: params.limit,
                snippet_radius: params.snippet_radius,
            },
            cursor,
            params.page_mode,
            || started_at.elapsed() >= params.deadline_budget,
        )
        .map_err(map_storage_error)?;
    encode_search_page_result(result, pending_invalidations, params.page_mode)
}

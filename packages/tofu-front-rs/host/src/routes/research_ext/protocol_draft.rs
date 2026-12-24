//! Dispatch an owner-scoped proposal grounded in one completed Research run.

use super::{direction_draft_source, valid_task_id, RUNS_NAMESPACE};
use crate::auth::AuthContext;
use crate::routes::{
    execution::{
        research_draft_contract::DraftScope, research_draft_prompt_digest, CompactionBilling,
        ResearchDraftRequest,
    },
    tenant_id_str, v4_bad_request, v4_json_response, v4_not_found, v4_problem,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_research::{json_util::sha256_hex, research::protocol_draft::ProtocolSource};

pub(super) async fn draft(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
    owner: i64,
    principal: Option<&AuthContext>,
    parsed: &Map<String, Value>,
) -> Response<BoxBody> {
    let direction = parsed
        .get("direction")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let idea_id = parsed
        .get("idea_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if direction.is_empty()
        || direction.chars().count() > 2000
        || idea_id.is_empty()
        || idea_id.chars().count() > 160
    {
        return v4_bad_request(
            method,
            "direction and idea_id are required within the Research limits",
            path,
            request_id,
        );
    }
    let lang = if parsed.get("lang").and_then(Value::as_str) == Some("zh") {
        "zh"
    } else {
        "en"
    };
    let (row, direction) = match parsed.get("source_task_id") {
        Some(Value::String(task)) if valid_task_id(task) => {
            let mut lookup = Map::new();
            lookup.insert(
                "namespace".to_owned(),
                Value::String(RUNS_NAMESPACE.to_owned()),
            );
            lookup.insert("key".to_owned(), Value::String(format!("{owner}:{task}")));
            let row = match routes.query("record.get", lookup).await {
                Ok(row) if row.is_null() => {
                    return v4_not_found(
                        method,
                        "Saved Research source not found",
                        path,
                        request_id,
                    )
                }
                Ok(row) => row,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if row["value"]["task_id"].as_str() != Some(task) {
                return v4_bad_request(
                    method,
                    "Stored Research source identity changed",
                    path,
                    request_id,
                );
            }
            (row, direction.to_owned())
        }
        Some(_) => {
            return v4_bad_request(
                method,
                "source_task_id must identify a saved research task",
                path,
                request_id,
            )
        }
        None => {
            use direction_draft_source::Error;
            match direction_draft_source::resolve(routes, owner, direction, lang).await {
                Ok(row) => {
                    let direction = row["value"]["direction"].as_str().unwrap_or_default().to_owned();
                    (row, direction)
                }
                Err(Error::Missing) => return v4_bad_request(method, "No persisted Research artifacts for this direction", path, request_id),
                Err(Error::Unconfirmed) => return v4_problem_with_code(method, StatusCode::CONFLICT, "research_draft_provenance_unconfirmed",
                    "The directional publication does not identify one exact completed Research source", path, request_id),
                Err(Error::Integrity) => return crate::routes::v4_internal_error(method, "internal_error", path, request_id),
                Err(Error::Storage(error)) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
    };
    let source_task_id = row["value"]["task_id"].as_str().unwrap_or_default();
    let source =
        match ProtocolSource::from_record(&row["value"], &direction, lang, idea_id, source_task_id)
        {
            Ok(source) => source,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "Selected idea is unavailable in the requested completed Research source",
                    path,
                    request_id,
                )
            }
        };
    let Some(source_version) = row["version"].as_u64().filter(|version| *version > 0) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "research_draft_source_changed",
            "The Research source has no verified revision",
            path,
            request_id,
        );
    };
    let model = match parsed.get("model") {
        Some(Value::String(model)) if !model.trim().is_empty() => model.trim().to_owned(),
        Some(Value::String(_)) | None => {
            super::super::server_config::default_conversation_model(routes)
        }
        Some(_) => return v4_bad_request(method, "model must be a string", path, request_id),
    };
    let retry_key = match headers.get("idempotency-key") {
        Some(key) => match key.to_str() {
            Ok(key) if !key.is_empty() => Some(key),
            _ => return v4_bad_request(method, "Invalid Idempotency-Key", path, request_id),
        },
        None => None,
    };
    let Some(execution) = routes.task_execution().cloned() else {
        return v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "research_draft_worker_unavailable",
            "The native Research protocol model owner is unavailable",
            path,
            request_id,
        );
    };
    let tenant = tenant_id_str(principal);
    let messages = source.messages();
    let billing = if let Some(principal) = principal
        .filter(|principal| !principal.via_open_mode && !principal.account_user_id.is_empty())
    {
        let data_dir = routes.data_dir();
        if super::super::billing::billing_enabled_async(data_dir.clone()).await {
            Some(CompactionBilling {
                wallet: principal.account_user_id.clone(),
                margin: super::super::billing::read_default_margin_async(data_dir).await,
            })
        } else {
            None
        }
    } else {
        None
    };
    let scope = DraftScope {
        owner: owner as u64,
        tenant,
        wallet: billing.as_ref().map(|account| account.wallet.clone()),
        retry_digest: retry_key.map(|key| sha256_hex(key.as_bytes())),
        source_task_id: source_task_id.to_owned(),
        source_version,
        idea_id: idea_id.to_owned(),
        model,
        prompt_digest: research_draft_prompt_digest(&messages),
    };
    let request = ResearchDraftRequest {
        messages,
        scope,
        billing,
    };
    match crate::spawn_blocking(move || execution.draft_research_protocol(owner, request)).await {
        Ok(Ok(text)) => match source.finalize(&text) {
            Ok(proposal) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({"draft":proposal}),
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "research_draft_invalid_proposal",
                "The provider returned no valid protocol proposal",
                path,
                request_id,
            ),
        },
        Ok(Err(error)) => v4_problem(
            method,
            error.status,
            &error.code,
            &error.title,
            &error.detail,
            path,
            request_id,
        ),
        Err(_) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "research_draft_worker_unavailable",
            "The native Research protocol model owner is unavailable",
            path,
            request_id,
        ),
    }
}
